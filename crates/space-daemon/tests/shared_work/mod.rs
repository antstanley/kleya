//! Work in `repo/` and `artifacts/` that reaches other hosts, with the real Git and `jj` in mounts
//! of the operating system's own client.
//!
//! `space-nfs/tests/support/kernel.rs` says what they need.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(target_os = "linux")]
mod attributes;
mod conflicts;
#[cfg(target_os = "linux")]
mod copied;
mod divided;
mod earlier;
mod following;
mod formats;
mod ignored;
mod jj_files;
mod jj_setting;
pub(super) mod killed;
mod marks;
mod moves;
mod narrow;
mod parts;
mod passed_on;
mod publication;
mod quarantines;
mod refused_git;
mod replaced;
mod tapped;
mod unmounts;

use super::{
    build_custom_attach_request, daemon_options,
    nfs_client::kernel::{can_mount, text, MountGuard, STEP_LIMIT},
    Node, SpaceAuthority, T0,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    crypto::{sign_space_grant, AttachSubkeys, HybridSigningKeyPair},
    fakes::{FakeClock, InMemoryObjectStore},
    limits::{
        CONTRIBUTED_OBJECT_MEMORY_BYTES, GC_GRANT_TTL_SECONDS, GC_RETENTION_SECONDS,
        IPC_VERSION_V1, SPACE_FORMAT,
    },
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse},
        GrantRole, IrohEndpointId, LeaseMode, SharedPublicationScope, SharedPublicationState,
        SharedPublicationStatus, SpaceIpcRequest, SpaceIpcResponse, UnpublishedArea, WorkspaceName,
    },
    ports::{Clock, ObjectStore},
};
use space_daemon::{ipc::ipc_request, run, run::RunningDaemon, worker::execute_worker};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tapped::TappedMounts;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Longest time that a kernel may go on by what it knew before a change of the daemon: `acdirmax`
/// is 3 seconds, and a busy machine needs some more.
const KNOWN_BEFORE_LIMIT: Duration = Duration::from_secs(20);

/// How long the hosts of a test that makes many commits may last. On macOS each new file waits for
/// `F_FULLFSYNC` and has a second one for its attributes, so one commit can take a second. The test
/// runner has the same limit for `parts`.
const MANY_COMMITS_LIMIT: Duration = if cfg!(target_os = "macos") {
    Duration::from_mins(12)
} else {
    Duration::from_mins(4)
};

/// A Space in a bucket that is in memory.
struct Lab {
    auth: SpaceAuthority,
    clock: Arc<FakeClock>,
    store: Arc<dyn ObjectStore>,
    /// How long the mounts of its hosts may last.
    limit: Duration,
    /// Newest format of the shared data that the daemons know which start from now on.
    format: u32,
}

/// A host with a mounted Space.
struct Host {
    // Unmounts before the directory that holds the mountpoint is removed. After a failure, that
    // would wait for the server for ever if this thread is the one that runs it.
    _guard: MountGuard,
    node: Node,
    mount: PathBuf,
    daemon: RunningDaemon,
    /// How long a script may take.
    step_limit: Duration,
}

fn name(workspace: &str) -> WorkspaceName {
    WorkspaceName::new(workspace).unwrap()
}

impl Lab {
    fn new(seed: u8) -> Self {
        let clock = Arc::new(FakeClock::new(T0));
        let time = Arc::clone(&clock) as Arc<dyn Clock>;
        let auth = SpaceAuthority::new("alpha", seed);
        let store = InMemoryObjectStore::new(time);
        auth.init(&store);
        Self {
            auth,
            clock,
            store: Arc::new(store),
            limit: 4 * STEP_LIMIT,
            format: SPACE_FORMAT,
        }
    }

    /// A host that contributes its work, because its grant names workspaces.
    async fn host(&self) -> Host {
        self.host_for(&["agent-1", "agent-2"]).await
    }

    /// A host that publishes its work for all hosts.
    async fn publisher(&self) -> Host {
        self.host_for(&[]).await
    }

    /// A host whose grant is for some workspaces only.
    async fn host_for(&self, workspaces: &[&str]) -> Host {
        self.host_with(workspaces, false).await
    }

    /// `follows` says whether it looks for contributions and claims by itself.
    async fn host_with(&self, workspaces: &[&str], follows: bool) -> Host {
        self.host_on(Node::new().await, workspaces, follows).await
    }

    async fn host_on(&self, node: Node, workspaces: &[&str], follows: bool) -> Host {
        let mount = node.tmp.path().join("mnt");
        let guard = MountGuard::with_limit(&mount, self.limit);
        let daemon = self.start_daemon(&node, follows);
        let script =
            "mkdir -p home && printf '[user]\\nname = \"Kleya\"\\nemail = \"k@example.com\"\
                      \\n[signing]\\nbehavior = \"drop\"\\n' > home/jj.toml";
        let mut made = Command::new("bash");
        made.args(["-ec", script]).current_dir(node.tmp.path());
        assert!(made.status().await.unwrap().success());
        let host = Host {
            node,
            mount,
            daemon,
            step_limit: self.limit / 4,
            _guard: guard,
        };
        host.grant(self, workspaces).await;
        host
    }

    fn start_daemon(&self, node: &Node, follows: bool) -> RunningDaemon {
        let mut options = daemon_options(
            "alpha",
            (&node.kleyad.run_dir, &node.state_dir()),
            Arc::clone(&self.store),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            Arc::new(TappedMounts::default()),
        );
        // Where the scripts have them. Without this, `jj` would write to the home directory of the
        // user who runs the tests.
        options.home_dir = Some(node.tmp.path().join("home"));
        options.config_home.clone_from(&options.home_dir);
        options.follows_contributions = follows;
        options.space_format = self.format;
        options.heartbeats_on_request = !follows;
        run::start(options, CancellationToken::new()).unwrap()
    }
}

impl Lab {
    /// The request that gives a daemon a grant for `workspaces`, or for all if there are none.
    async fn grant_for(
        &self,
        daemon: &RunningDaemon,
        mount: &Path,
        workspaces: &[&str],
    ) -> SpaceIpcRequest {
        let (ipc_version, now) = (IPC_VERSION_V1, self.clock.now_unix());
        let enroll = SpaceIpcRequest::EnrollInfo { ipc_version };
        let enroll = ipc_request(daemon.control_socket(), &enroll).await.unwrap();
        let (role, from, until) = (GrantRole::Writer, now - 10, now + 10 * 86_400);
        let workspaces = workspaces.iter().map(|workspace| name(workspace)).collect();
        let mut attach =
            build_custom_attach_request(&self.auth, &enroll, role, workspaces, from, until);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut attach
        {
            *mountpoint = Some(mount.display().to_string());
            *headless = mountpoint.is_none();
        }
        attach
    }

    /// Delete everything that nothing has needed for longer than it is kept.
    async fn collect_garbage(&self) -> u64 {
        self.clock.advance(2 * GC_RETENTION_SECONDS);
        let (ml_seed, ed_seed) = ([0x31; 32], [0x32; 32]);
        let key = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let (member, now) = (
            IrohEndpointId::from_bytes([0x33; 32]),
            self.clock.now_unix(),
        );
        let (root, access) = (&self.auth.root, &self.auth.access);
        let (public, role) = (key.public_key().clone(), GrantRole::Writer);
        let until = now + GC_GRANT_TTL_SECONDS;
        let grant = sign_space_grant(root, access, member, public, role, vec![], now, until);
        let lock = WorkerLockAuthority {
            member,
            workspace: name("gc"),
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
        let store = Arc::clone(&self.store);
        let operator = tempfile::tempdir().unwrap();
        match execute_worker(request, Some(store), operator.path()).await {
            Ok(WorkerResponse::GcReport { deleted, .. }) => deleted,
            other => panic!("expected a report, got {other:?}"),
        }
    }
}

impl Host {
    /// Mount the Space, or go on with a new grant.
    async fn grant(&self, lab: &Lab, workspaces: &[&str]) {
        let attach = lab.grant_for(&self.daemon, &self.mount, workspaces).await;
        assert_eq!(self.ipc(attach).await, SpaceIpcResponse::Ok);
    }

    async fn ipc(&self, request: SpaceIpcRequest) -> SpaceIpcResponse {
        let asked = ipc_request(self.daemon.control_socket(), &request);
        asked.await.unwrap()
    }

    async fn attach(&self, workspace: &str, takeover: bool) {
        let attached = self.ipc(SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: name(workspace),
            mode: Some(LeaseMode::Optimistic),
            takeover,
        });
        assert_eq!(attached.await, SpaceIpcResponse::Ok);
    }

    async fn try_release(&self, workspace: &str) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::WsRelease {
            ipc_version: IPC_VERSION_V1,
            workspace: name(workspace),
        })
        .await
    }

    async fn release(&self, workspace: &str) {
        assert_eq!(self.try_release(workspace).await, SpaceIpcResponse::Ok);
    }

    async fn flush(&self, workspace: &str) {
        let daemon = self.daemon.daemon();
        let flushed = Box::pin(daemon.flush_workspace(&name(workspace))).await;
        flushed.unwrap();
    }

    async fn shared(&self) -> SharedPublicationStatus {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { durability, .. } => durability.unwrap().shared,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// The keys of the artifacts here, and whether each is published.
    async fn artifacts(&self) -> Vec<(String, bool)> {
        let request = SpaceIpcRequest::ListArtifacts {
            ipc_version: IPC_VERSION_V1,
            after: None,
        };
        match self.ipc(request).await {
            SpaceIpcResponse::Artifacts { artifacts, more } if !more => {
                let entries = artifacts.into_iter();
                entries.map(|entry| (entry.key, entry.published)).collect()
            }
            other => panic!("expected all artifacts, got {other:?}"),
        }
    }

    /// Content that the server has at `path`, whatever the kernel remembers.
    async fn served(&self, path: &str) -> Option<Vec<u8>> {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let file = vfs.lookup_rel_path(path).unwrap()?;
        Some(vfs.read(file, 0, 8192).await.unwrap().data)
    }

    /// Store the workspace with what it contributes.
    async fn publish(&self, workspace: &str) {
        self.flush(workspace).await;
        let shared = self.shared().await;
        assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    }

    /// Apply what others have contributed.
    async fn follow(&self) {
        Box::pin(self.daemon.daemon().apply_contributions()).await;
        assert_eq!(self.shared().await.last_error, None);
    }

    /// Run a script in the root of the mount and return its status and what it printed.
    async fn try_sh(&self, script: &str) -> (bool, String) {
        let home = self.node.tmp.path().join("home");
        let mut command = Command::new("bash");
        command
            .args(["-ec", &format!("cd \"$1\"\n{script}"), "bash"])
            .arg(&self.mount)
            // The daemon of this process has to answer before a process can start in the mount.
            .current_dir("/")
            .env("LC_ALL", "C")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("JJ_CONFIG", home.join("jj.toml"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("GIT_AUTHOR_NAME", "Kleya")
            .env("GIT_AUTHOR_EMAIL", "k@example.com")
            .env("GIT_COMMITTER_NAME", "Kleya")
            .env("GIT_COMMITTER_EMAIL", "k@example.com")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let ended = tokio::time::timeout(self.step_limit, command.output()).await;
        let output = ended.expect("the script does not end").unwrap();
        let printed = format!("{}{}", text(&output.stdout), text(&output.stderr));
        (output.status.success(), printed.trim().to_owned())
    }

    async fn sh(&self, script: &str) -> String {
        let (is_done, printed) = self.try_sh(script).await;
        assert!(is_done, "{script}:\n{printed}");
        printed
    }

    /// Run a script again and again until it prints `expected`.
    async fn prints(&self, script: &str, expected: &str) {
        let since = Instant::now();
        loop {
            let (is_done, printed) = self.try_sh(script).await;
            if is_done && printed == expected {
                return;
            }
            assert!(
                since.elapsed() < KNOWN_BEFORE_LIMIT,
                "{script}:\n{printed}\ninstead of:\n{expected}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stop(self) {
        let stopped = tokio::time::timeout(STEP_LIMIT, self.daemon.shutdown()).await;
        stopped.unwrap().unwrap();
        self.node.kleyad.stop().await;
    }
}

/// Wait until two hosts are peers. They find each other by themselves.
async fn connect(a: &Host, b: &Host) {
    let since = Instant::now();
    for host in [a, b] {
        while host.daemon.daemon().mesh().online_peer_count().await != 1 {
            assert!(since.elapsed() < STEP_LIMIT, "the hosts do not connect");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Create the repository, and a worktree in `ws/agent-1` with one commit on `main`.
const GIT_REPOSITORY: &str = "
    git init -q --bare repo/.git
    git -C repo/.git config worktree.useRelativePaths true
    git -C repo/.git worktree add -q --orphan -b main \"$PWD/ws/agent-1\"
    cd ws/agent-1
    echo one > one.txt
    git add one.txt
    git commit -qm one";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_reach_a_host_that_holds_nothing() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD0);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let first = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    // Programs of a host are its own.
    a.sh(
        "cd repo/.git; mkdir -p hooks; echo 'exit 1' > hooks/post-checkout
          git config core.sshCommand 'touch /tmp/never'",
    )
    .await;
    a.publish("agent-1").await;
    b.follow().await;
    let main = "git -C repo/.git rev-parse refs/space/agent-1/main";
    b.prints(main, &first).await;
    let show = "git -C repo/.git show refs/space/agent-1/main:one.txt";
    b.prints(show, "one").await;
    let checked = b.sh("git -C repo/.git fsck --strict --no-dangling").await;
    assert!(!checked.contains("missing"), "{checked}");
    let (_, foreign) = b.try_sh("ls repo/.git/hooks; cat repo/.git/config").await;
    let has_program = foreign.contains("post-checkout") || foreign.contains("sshCommand");
    assert!(!has_program, "{foreign}");

    a.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two; git branch side")
        .await;
    let second = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(main, &second).await;
    b.prints(&main.replace("main", "side"), &second).await;
    // A branch that is gone there is gone here.
    a.sh("git -C ws/agent-1 branch -D side").await;
    a.publish("agent-1").await;
    b.follow().await;
    let refs = "git -C repo/.git for-each-ref --format='%(refname)'";
    let names = "refs/space/agent-1/head\nrefs/space/agent-1/main";
    b.prints(refs, names).await;
    a.stop().await;
    b.stop().await;
}

/// Create `new/two.txt` with an attribute, which the client keeps in `new/._two.txt`. The directory
/// is a new one, because Apple's client creates no `._` file in one that it has just listed. And the
/// attribute is a real one: when `two.txt` is created, macOS 26 removes a `._two.txt` that is not
/// in its format.
#[cfg(target_os = "macos")]
const ATTRIBUTES: &str = "
    echo two > \"$HOME/two.txt\"
    xattr -w user.kleya kept \"$HOME/two.txt\"
    mkdir ws/agent-1/new
    cp \"$HOME/two.txt\" ws/agent-1/new/";
#[cfg(not(target_os = "macos"))]
const ATTRIBUTES: &str = "
    mkdir ws/agent-1/new
    { printf '\\0\\5\\26\\7'; head -c 4092 /dev/zero; } > ws/agent-1/new/._two.txt
    echo two > ws/agent-1/new/two.txt";

/// macOS keeps the extended attributes of `<name>` in a file `._<name>`, which stays on its host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attributes_of_macos_stay_on_their_host_and_are_not_committed() {
    if !can_mount() {
        return;
    }
    let tools = [
        (GIT_REPOSITORY, "git add -A; git ls-files --cached"),
        (JJ_REPOSITORY, "jj file list"),
    ];
    for (repository, tracked) in tools {
        let lab = Lab::new(0xD9);
        let (a, b) = (lab.host().await, lab.host().await);
        a.attach("agent-1", false).await;
        a.sh(repository).await;
        a.sh(ATTRIBUTES).await;
        let path = "ws/agent-1/new/._two.txt";
        let content = a.served(path).await;
        assert!(content.is_some());
        // A file of the user can have such a name.
        a.sh("echo mine > ws/agent-1/new/._mine").await;
        let tracked = a.sh(&format!("cd ws/agent-1; {tracked}")).await;
        assert!(tracked.contains("new/two.txt"), "{tracked}");
        assert!(!tracked.contains("._"), "{tracked}");
        assert_eq!(a.served(path).await, content);
        a.release("agent-1").await;
        b.attach("agent-1", false).await;
        assert_eq!(b.served(path).await, None);
        b.prints("cd ws/agent-1/new; cat two.txt ._mine", "two\nmine")
            .await;
        a.stop().await;
        b.stop().await;
    }
}

/// The one thread of this runtime answers the kernel, so nothing may wait on it for a command that
/// uses the mount.
#[tokio::test]
async fn commands_in_the_mount_do_not_wait_for_themselves() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD8);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.publish("agent-1").await;
    let topic = a
        .sh("cd ws/agent-1; jj log --no-graph -r topic -T commit_id")
        .await;
    b.follow().await;
    b.prints("git -C repo/.git rev-parse space/agent-1/topic", &topic)
        .await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_git_workspace_moves_with_its_branches_index_and_artifacts() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD1);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(
        "echo built > artifacts/.part; mv artifacts/.part artifacts/report.txt
          cd ws/agent-1; echo two > two.txt; git add two.txt; echo three > three.txt",
    )
    .await;
    let first = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    let status = "git -C ws/agent-1 status --porcelain";
    let changes = "A  two.txt\n?? three.txt";
    a.prints(status, changes).await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    b.prints(status, changes).await;
    b.prints("git -C ws/agent-1 symbolic-ref HEAD", "refs/heads/main")
        .await;
    b.prints("git -C ws/agent-1 rev-parse main", &first).await;
    b.prints("cat artifacts/report.txt", "built").await;
    b.sh("cd ws/agent-1; git commit -qm two").await;
    let second = b.sh("git -C ws/agent-1 rev-parse HEAD").await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    a.prints("git -C ws/agent-1 rev-parse main", &second).await;
    a.prints(status, "?? three.txt").await;
    let shared = a.shared().await;
    assert_eq!(shared.last_error, None);
    assert!(shared.diverged_refs.is_empty() && shared.conflict_paths.is_empty());
    a.stop().await;
    b.stop().await;
}

/// Share a repository of `jj` between the workspaces of a Space, with one change in `agent-1`.
const JJ_REPOSITORY: &str = "
    git init -q --bare repo/.git
    cd ws/agent-1
    jj git init --quiet --git-repo ../../repo/.git
    cp -R .jj/repo/. ../../repo/.jj/repo/
    # The daemon configures what is at '.jj/repo', which must not grow while 'rm' empties it.
    mv .jj/repo .jj/made; rm -rf .jj/made
    printf ../../../repo/.jj/repo > .jj/repo
    printf ../../../.git > ../../repo/.jj/repo/store/git_target
    echo one > one.txt
    jj describe --quiet -m one
    jj bookmark create --quiet topic -r @
    jj new --quiet";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_jj_workspace_moves_with_its_operations() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD2);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; echo two > two.txt; jj describe --quiet -m two")
        .await;
    let log = "cd ws/agent-1; jj log --no-graph -T 'change_id ++ \" \" ++ commit_id ++ \" \" \
               ++ bookmarks ++ \"\\n\"'";
    let expected = a.sh(log).await;
    a.publish("agent-1").await;
    b.follow().await;
    let topic = a
        .sh("cd ws/agent-1; jj log --no-graph -r topic -T commit_id")
        .await;
    b.prints(
        "git -C repo/.git rev-parse refs/space/agent-1/topic",
        &topic,
    )
    .await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    b.prints(log, &expected).await;
    b.prints("cat ws/agent-1/two.txt", "two").await;
    b.sh("cd ws/agent-1; echo three > three.txt; jj commit --quiet -m three")
        .await;
    let expected = b.sh(log).await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    a.prints(log, &expected).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_on_two_hosts_is_kept_where_it_diverges() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD3);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo a > artifacts/a; mv artifacts/a artifacts/report.txt")
        .await;
    let of_a = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.release("agent-1").await;

    // This host has a branch of the same name with another history, and another report.
    b.attach("agent-2", false).await;
    b.sh(&GIT_REPOSITORY
        .replace("agent-1", "agent-2")
        .replace("one", "other"))
        .await;
    b.sh("echo b > artifacts/b; mv artifacts/b artifacts/report.txt")
        .await;
    let of_b = b.sh("git -C ws/agent-2 rev-parse HEAD").await;
    b.attach("agent-1", false).await;
    b.prints("git -C repo/.git rev-parse main", &of_b).await;
    b.prints("git -C ws/agent-1 rev-parse HEAD", &of_a).await;
    b.prints("git -C ws/agent-1 status --porcelain", "").await;
    b.prints("cat artifacts/report.txt", "b").await;
    let shared = b.shared().await;
    let ([copy], [path]) = (&shared.diverged_refs[..], &shared.conflict_paths[..]) else {
        panic!("{shared:?}");
    };
    b.prints(&format!("git -C repo/.git rev-parse {copy}"), &of_a)
        .await;
    b.prints(&format!("cat {path}"), "a").await;
    // Once a program has deleted the copies there is nothing to report.
    b.sh(&format!("git -C repo/.git update-ref -d {copy}; rm {path}"))
        .await;
    let shared = b.shared().await;
    assert!(shared.diverged_refs.is_empty() && shared.conflict_paths.is_empty());
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_without_a_branch_is_shown_and_what_stays_is_named() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD4);
    let (a, b) = (lab.host_for(&["agent-1"]).await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    // A branch may have the name of the workspace, but not that of its current commit.
    a.sh(
        "cd ws/agent-1; git branch agent-1; git branch head; git tag v1; git notes add -m note
          git switch -q --detach
          echo two > two.txt; git add two.txt; git commit -qm two",
    )
    .await;
    let detached = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.publish("agent-1").await;
    let left = a.shared().await.unpublished;
    assert_eq!(left, ["refs/heads/head", "refs/notes/commits"]);
    b.follow().await;
    let refs = "git -C repo/.git for-each-ref --format='%(refname:lstrip=2)'";
    b.prints(refs, "agent-1/agent-1\nagent-1/head\nagent-1/main")
        .await;
    let head = "git -C repo/.git rev-parse refs/space/agent-1/head";
    b.prints(head, &detached).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_artifacts_that_were_renamed_into_place_leave_the_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDF);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(
        "cd artifacts; echo built > .part; mkdir logs drafts; echo half > .kleya-publish-1
          cp .part done.tmp; mv done.tmp done.txt; cp .part log; mv log logs/1
          echo half > half.txt; echo half > drafts/x; ln -s /etc/hosts link",
    )
    .await;
    a.publish("agent-1").await;
    let local = [
        "artifacts/.part",
        "artifacts/drafts/x",
        "artifacts/half.txt",
    ];
    let local = [&local[..], &["artifacts/link"]].concat();
    assert_eq!(a.shared().await.unpublished, local);
    b.follow().await;
    let list = "cd artifacts/.ws/agent-1; find . | LC_ALL=C sort";
    b.prints(list, ".\n./done.txt\n./logs\n./logs/1").await;
    let shown = [".ws/agent-1/done.txt", ".ws/agent-1/logs/1"];
    assert_eq!(b.artifacts().await, shown.map(|key| (key.to_owned(), true)));

    // A file is contributed once it is renamed. If a program has one open that is deleted, the
    // file has a second name, which is nothing to share.
    let open = std::fs::File::open(a.mount.join("artifacts/logs/1")).unwrap();
    a.sh("cd artifacts; mv half.txt whole.txt; rm -r .part drafts link; rm logs/1")
        .await;
    a.prints("ls -A artifacts/logs | grep -c '^\\.nfs'", "1")
        .await;
    a.publish("agent-1").await;
    drop(open);
    assert_eq!(a.shared().await.unpublished, Vec::<String>::new());
    let all = ".\n./done.txt\n./logs\n./logs/1\n./whole.txt";
    b.follow().await;
    b.prints(list, all).await;

    // The next holder of the workspace goes on contributing all of them.
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints("cat artifacts/whole.txt", "half").await;
    b.publish("agent-1").await;
    assert_eq!(b.shared().await.unpublished, Vec::<String>::new());
    a.follow().await;
    a.prints(list, all).await;

    // A file in which macOS keeps attributes stays on its host. One of the user can have such a
    // name, and an empty one is always the user's.
    b.sh(
        "cd artifacts; printf '\\000\\005\\026\\007\\000' > .attributes
          mv .attributes ._done.txt; echo mine > .mine; mv .mine ._mine
          : > .empty; mv .empty ._empty",
    )
    .await;
    b.publish("agent-1").await;
    a.follow().await;
    a.prints(
        "ls -A artifacts/.ws/agent-1 | grep '^[.]_'",
        "._empty\n._mine",
    )
    .await;
    let mut listed = a.artifacts().await;
    listed.retain(|(key, _)| key.contains("._"));
    let shown = [".ws/agent-1/._empty", ".ws/agent-1/._mine"];
    assert_eq!(listed, shown.map(|key| (key.to_owned(), true)));
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merged_contribution_stays_complete_without_its_origin() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD5);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(
        "cd ws/agent-1; git switch -qc side; head -c 300000 /dev/urandom > large.bin
          git add large.bin; git commit -qm large",
    )
    .await;
    let sum = a.sh("sha256sum < ws/agent-1/large.bin").await;
    a.publish("agent-1").await;

    b.attach("agent-2", false).await;
    b.follow().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s space/agent-1/side",
        "large",
    )
    .await;
    b.sh(
        "git -C repo/.git worktree add -q -b merged \"$PWD/ws/agent-2\" space/agent-1/main
          cd ws/agent-2; echo b > b.txt; git add b.txt; git commit -qm b
          git merge -q --no-edit space/agent-1/side",
    )
    .await;
    b.publish("agent-2").await;
    // The origin forgets the commit, and nothing keeps its objects but the merge.
    a.sh(
        "cd ws/agent-1; git switch -q main; git branch -qD side; rm -rf ../../repo/.git/logs
          rm -rf ../../repo/.git/worktrees/agent-1/logs; git gc -q --prune=now",
    )
    .await;
    a.publish("agent-1").await;
    b.follow().await;
    assert!(lab.collect_garbage().await > 0);

    let c = lab.host().await;
    c.follow().await;
    let large = "git -C repo/.git show space/agent-2/merged:large.bin | sha256sum";
    c.prints(large, &sum).await;
    let checked = c.sh("git -C repo/.git fsck --strict --no-dangling").await;
    assert!(!checked.contains("missing"), "{checked}");
    for host in [a, b, c] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_with_other_content_never_reaches_another_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD6);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.follow().await;
    let first = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    // A program of the writer replaces the content of a file in a commit.
    a.sh(
        "cd ws/agent-1; echo good > new.txt; git add new.txt; git commit -qm new
          cp -R ../../repo/.git/objects ../../artifacts/objects
          forged=$(echo forged | git hash-object -w --stdin); good=$(git rev-parse HEAD:new.txt)
          cd ../../repo/.git/objects
          mv -f ${forged:0:2}/${forged:2} ${good:0:2}/${good:2}",
    )
    .await;
    let good = a.sh("git -C ws/agent-1 rev-parse HEAD:new.txt").await;
    a.flush("agent-1").await;
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    let problem = b.shared().await.last_error.expect("a problem");
    assert!(problem.contains(&good), "{problem}");
    let main = "git -C repo/.git rev-parse space/agent-1/main";
    b.prints(main, &first).await;
    let (is_there, _) = b
        .try_sh(&format!("git -C repo/.git cat-file -e {good}"))
        .await;
    assert!(!is_there);

    a.sh("cp -Rf artifacts/objects/. repo/.git/objects/; rm -rf artifacts/objects")
        .await;
    let second = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(main, &second).await;
    b.prints("git -C repo/.git show space/agent-1/main:new.txt", "good")
        .await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_contribution_that_cannot_be_stored_holds_up_the_release_and_no_edit() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD7);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    a.sh(
        "cp repo/.git/config artifacts/config; echo '[broken' >> repo/.git/config
          echo edit > ws/agent-1/edit.txt; echo x > repo/.git/objects/x",
    )
    .await;
    a.flush("agent-1").await;
    let shared = a.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Failing, "{shared:?}");
    let refused = a.try_release("agent-1").await;
    let SpaceIpcResponse::Error { reason, .. } = refused else {
        panic!("released without its commits: {refused:?}");
    };
    assert!(reason.contains("branches"), "{reason}");

    a.sh("cp artifacts/config repo/.git/config; rm artifacts/config")
        .await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints("cat ws/agent-1/edit.txt", "edit").await;
    b.prints("git -C ws/agent-1 status --porcelain", "?? edit.txt")
        .await;
    a.stop().await;
    b.stop().await;
}
