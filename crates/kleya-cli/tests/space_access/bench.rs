//! One Space whose bucket is in the memory of the test. `kleya` is the real program, and its
//! `kleya-spaced worker` is a script that has the test run the real worker in this process. A
//! test can so end the worker, or change the bucket, at any request.

use super::{kill_group, Signal};
use crate::{open_home::OpenHome, own_config::without_config};
use kleya_cli::bindings::BindingStore;
use kleya_core::{
    remote::Enrollment, Blake3Digest as CoreDigest, IrohEndpointId as CoreEndpoint, PluginName,
};
use kleya_ipc::{HostBinding, HostBindingState, NodeKind};
use space_core::{
    access::{AccessHeads, AccessState, StoredAccess, VerifiedAccess},
    authority::{open_record, LEASE_AAD, PEER_PRESENCE_AAD},
    crypto::{
        s3_keys, sign_peer_presence, sign_space_grant_at, sign_workspace_lease, DecodedKeyEnvelope,
        HybridSigningKeyPair, MlKem768KeyPair, SpaceDomainKeys,
    },
    fakes::{FakeClock, InMemoryObjectStore},
    limits::SPACE_FORMAT,
    merkle::empty_workspace_digest,
    model::{
        worker::{WorkerRequest, WorkerResponse},
        GrantRole, HostBuild, IrohEndpointId, KeyEnvelope, KeyId, LeaseMode, MountSupport,
        SiteLabel, SpaceConfig, SpaceGrant, SpaceIpcResponse, VcsMode, WorkspaceLease,
        WorkspaceName,
    },
    ports::{
        Clock as _, Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord,
        SystemClock,
    },
    Result, SpaceError,
};
use space_daemon::{records::put_sealed, service::error_code, worker::execute_worker};
use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tracing::instrument::WithSubscriber as _;

pub const DAY: u64 = 86_400;

/// What becomes of one run of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Answer,
    /// It does its work and ends without an answer.
    LoseAnswer,
    /// It ends at its store request with this number, before or after that takes effect.
    EndAt(usize, When),
    /// The access record that it writes takes effect, but the store refuses the client's
    /// repetition of the write. Then this many requests fail.
    RefuseRepetition(usize),
    /// Every request fails.
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Before,
    After,
}

/// One run of the worker before it begins.
#[derive(Debug, Clone)]
pub struct Turn {
    /// The machine that asks.
    pub machine: PathBuf,
    pub kind: &'static str,
    /// Bucket of the Space.
    pub bucket: String,
}

type Step = Pin<Box<dyn Future<Output = Fate> + Send>>;
type Hook = Arc<dyn Fn(Turn) -> Step + Send + Sync>;

/// The bucket as one worker reaches it.
struct Line {
    disk: Arc<InMemoryObjectStore>,
    fate: Fate,
    count: AtomicUsize,
    /// Requests that are still to fail.
    failing: AtomicUsize,
    ended: Notify,
}

impl Line {
    async fn pass<T>(&self, request: impl Future<Output = Result<T>> + Send) -> Result<T> {
        let number = self.count.fetch_add(1, Ordering::SeqCst);
        let fail = |left: usize| left.checked_sub(1);
        let is_cut = self
            .failing
            .try_update(Ordering::SeqCst, Ordering::SeqCst, fail);
        if is_cut.is_ok() {
            let cut = std::io::Error::other("connection cut");
            return Err(SpaceError::storage("test", cut));
        }
        match self.fate {
            Fate::EndAt(end, when) if number == end => {
                if when == When::After {
                    let _ = request.await;
                }
                self.ended.notify_one();
                std::future::pending().await
            }
            _ => request.await,
        }
    }
}

#[async_trait::async_trait]
impl ObjectStore for Line {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.pass(self.disk.get(key)).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.pass(self.disk.get_record(key)).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.pass(self.disk.get_if_changed(key, etag)).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.pass(self.disk.get_range(key, start, end)).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let etag = self.pass(self.disk.put(key, body, condition)).await?;
        match self.fate {
            Fate::RefuseRepetition(failing) if key == s3_keys::access() => {
                self.failing.store(failing, Ordering::SeqCst);
                let key = key.to_owned();
                Err(SpaceError::PreconditionFailed { key })
            }
            _ => Ok(etag),
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.pass(self.disk.delete(key)).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.pass(self.disk.list(prefix)).await
    }
}

/// The stderr of the workers.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut *self.0.lock().unwrap(), bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Answers every `kleya-spaced worker` of the test.
struct Workers {
    /// The buckets by name.
    disks: Mutex<BTreeMap<String, Arc<InMemoryObjectStore>>>,
    hook: Mutex<Option<Hook>>,
    /// Whether the last worker was ended by [`Fate::EndAt`].
    was_ended: AtomicBool,
    log: Log,
}

fn kind_of(request: &WorkerRequest) -> &'static str {
    match request {
        WorkerRequest::AccessRead { .. } => "access-read",
        WorkerRequest::AccessReplace { .. } => "access-replace",
        WorkerRequest::AccessSearch { .. } => "access-search",
        WorkerRequest::Init { .. } => "init",
        WorkerRequest::InitCheck { .. } => "init-check",
        WorkerRequest::RaiseFormat { .. } => "raise-format",
        _ => "other",
    }
}

impl Workers {
    async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(Arc::clone(&self).answer(stream));
        }
    }

    async fn answer(self: Arc<Self>, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let (mut machine, mut request) = (String::new(), String::new());
        stream.read_line(&mut machine).await.unwrap();
        stream.read_line(&mut request).await.unwrap();
        let machine = PathBuf::from(machine.trim_end());
        // A worker that was stopped with its `kleya` sends nothing.
        let Ok(document) = serde_json::from_str::<serde_json::Value>(&request) else {
            return;
        };
        let bucket = document["config"]["bucket"].as_str().unwrap().to_owned();
        let request: WorkerRequest = serde_json::from_value(document).unwrap();
        let disk = Arc::clone(&self.disks.lock().unwrap()[&bucket]);
        let hook = self.hook.lock().unwrap().clone();
        let kind = kind_of(&request);
        let turn = Turn {
            machine: machine.clone(),
            kind,
            bucket,
        };
        let fate = match hook {
            Some(hook) => hook(turn).await,
            None => Fate::Answer,
        };
        let failing = if fate == Fate::Offline { usize::MAX } else { 0 };
        let line = Arc::new(Line {
            disk,
            fate,
            count: AtomicUsize::new(0),
            failing: AtomicUsize::new(failing),
            ended: Notify::new(),
        });
        let store = Arc::clone(&line) as Arc<dyn ObjectStore>;
        let state = machine.join("worker-state");
        let log = self.log.clone();
        let log = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || log.clone());
        let work = Box::pin(execute_worker(request, Some(store), &state));
        let work = work.with_subscriber(log.finish());
        let result = tokio::select! {
            result = work => result,
            () = line.ended.notified() => {
                self.was_ended.store(true, Ordering::SeqCst);
                return;
            }
        };
        if fate == Fate::LoseAnswer {
            return;
        }
        let answer = result.unwrap_or_else(|err| WorkerResponse::Error {
            code: error_code(&err),
            reason: err.to_string(),
        });
        let answer = serde_json::to_vec(&answer).unwrap();
        // `kleya` may have ended in the meantime.
        let _ = stream.get_mut().write_all(&answer).await;
    }
}

/// What a command printed, and its exit code.
#[derive(Debug)]
pub struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    /// Without the configuration file of the test in the commands that it proposes.
    pub stderr: String,
    /// All of stderr, as it was printed.
    pub printed: String,
}

impl Out {
    pub fn new(code: Option<i32>, stdout: String, printed: String) -> Self {
        Self {
            code,
            stdout,
            stderr: without_config(&printed),
            printed,
        }
    }

    #[track_caller]
    pub fn exits(self, code: i32) -> Self {
        assert_eq!(self.code, Some(code), "{self:#?}");
        self
    }
}

/// Home directory of one user of `kleya`.
pub struct Machine {
    home: OpenHome,
}

impl Machine {
    pub fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    /// The local copy of the access record.
    pub fn copy(&self) -> Option<Vec<u8>> {
        fs::read(self.path("spaces/alpha.access")).ok()
    }

    pub fn put_copy(&self, bytes: &[u8]) {
        let path = self.path("spaces/alpha.access");
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    pub fn bindings(&self) -> BindingStore {
        BindingStore::open_at(self.path("bindings")).unwrap()
    }

    /// Store a binding for the Node `name`, on which `member` runs.
    pub fn bind(&self, name: &str, member: &Member, state: HostBindingState) {
        let hex = |digit: &str| CoreDigest::new(digit.repeat(64)).unwrap();
        let binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: name.into(),
            nonce: CoreDigest::new(blake3_hex(name)).unwrap(),
            delivery_key: None,
            controller: CoreEndpoint::new("a".repeat(64)).unwrap(),
            node_endpoint: Some(CoreEndpoint::new(member.endpoint.to_hex()).unwrap()),
            node_pqc: Some(hex("2")),
            pairing_key: Some(hex("3")),
            enrollment: Enrollment::Fingerprint,
            state,
            revoke_acknowledged: false,
        };
        self.bindings().save(&binding, None).unwrap();
    }

    /// `kleya space <args>`.
    pub fn command(&self, args: &[&str]) -> tokio::process::Command {
        self.kleya(&[&["space"], args].concat())
    }

    pub fn kleya(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env_remove("XDG_STATE_HOME")
            .env("HOME", self.home.path())
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_BINDINGS_DIR", self.path("bindings"))
            .env("KLEYA_SPACES_DIR", self.path("spaces"))
            .arg("--config")
            .arg(self.path("config.toml"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Signals of the test reach this group only.
            .process_group(0);
        command
    }

    /// Run `kleya space <args>` without a terminal.
    pub async fn run(&self, args: &[&str]) -> Out {
        finish(self.command(args).spawn().unwrap()).await
    }

    /// Run `kleya space <args>` while nobody reads its result.
    pub async fn run_unread(&self, args: &[&str]) -> Out {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut command = self.command(args);
        command.stdout(Stdio::from(writer));
        let done = command.spawn().unwrap().wait_with_output().await.unwrap();
        let printed = String::from_utf8(done.stderr).unwrap();
        Out::new(done.status.code(), String::new(), printed)
    }

    /// Run `kleya space <args>` on a terminal on which `answer` has been typed.
    pub async fn run_with(&self, args: &[&str], answer: &str) -> Out {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = self.command(args);
        command.stdin(Stdio::from(pty.slave));
        let mut terminal = fs::File::from(pty.master);
        terminal.write_all(answer.as_bytes()).unwrap();
        finish(command.spawn().unwrap()).await
    }

    /// Interrupt `kleya space <args>` while its question is on a terminal.
    pub async fn interrupt_question(&self, args: &[&str]) -> Out {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = self.command(args);
        command.stdin(Stdio::from(pty.slave));
        let mut child = command.spawn().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut asked = String::new();
        while !asked.contains("[y/N]") {
            let mut byte = [0];
            stderr.read_exact(&mut byte).await.unwrap();
            asked.push(char::from(byte[0]));
        }
        kill_group(child.id().unwrap(), Signal::INT);
        child.stderr = Some(stderr);
        finish(child).await
    }

    /// Start `kleya space <args>` and send its group `signal` as soon as `reached` returns.
    pub async fn stop(&self, args: &[&str], signal: Signal, reached: impl Future) -> Out {
        self.stop_by(args, reached, |group| kill_group(group, signal))
            .await
    }

    /// The same on a terminal on which `answer` has been typed.
    pub async fn stop_with(
        &self,
        args: &[&str],
        answer: &str,
        signal: Signal,
        reached: impl Future,
    ) -> Out {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = self.command(args);
        command.stdin(Stdio::from(pty.slave));
        let mut terminal = fs::File::from(pty.master);
        terminal.write_all(answer.as_bytes()).unwrap();
        let send = |group| kill_group(group, signal);
        Self::stop_child(command, reached, send).await
    }

    /// Interrupt what `kleya space <args>` has started as soon as `reached` returns, and `kleya`
    /// itself a little later.
    pub async fn interrupt_worker_first(&self, args: &[&str], reached: impl Future) -> Out {
        let send = |group| {
            interrupt_children(group);
            std::thread::sleep(Duration::from_millis(200));
            kill_group(group, Signal::INT);
        };
        self.stop_by(args, reached, send).await
    }

    async fn stop_by(&self, args: &[&str], reached: impl Future, send: impl FnOnce(u32)) -> Out {
        Self::stop_child(self.command(args), reached, send).await
    }

    async fn stop_child(
        mut command: tokio::process::Command,
        reached: impl Future,
        send: impl FnOnce(u32),
    ) -> Out {
        let child = command.spawn().unwrap();
        let group = child.id().unwrap();
        let mut output = Box::pin(finish(child));
        // A connection that `reached` gives stays open, so that only the signal ends the wait.
        let _open = tokio::select! {
            output = &mut output => panic!("ended before it was stopped: {output:#?}"),
            open = reached => {
                send(group);
                open
            }
        };
        output.await
    }
}

/// Send SIGINT to what `kleya` has started in its process group, and not to `kleya` itself.
fn interrupt_children(kleya: u32) {
    let listed = std::process::Command::new("pgrep")
        .args(["-g", &kleya.to_string()])
        .output()
        .unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    let kleya = kleya.to_string();
    let pids: Vec<&str> = listed.lines().filter(|pid| *pid != kleya).collect();
    assert!(!pids.is_empty(), "no worker runs");
    let mut kill = std::process::Command::new("kill");
    let sent = kill.arg("-INT").args(&pids).status().unwrap();
    assert!(sent.success());
}

fn blake3_hex(text: &str) -> String {
    space_core::model::Blake3Digest::hash(text.as_bytes()).to_hex()
}

pub async fn finish(mut child: tokio::process::Child) -> Out {
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (read_out, read_err) = tokio::join!(
        out.read_to_string(&mut stdout),
        err.read_to_string(&mut stderr)
    );
    read_out.and(read_err).unwrap();
    Out::new(child.wait().await.unwrap().code(), stdout, stderr)
}

/// One daemon as the bucket shows it: its endpoint, its two keys and its grant.
pub struct Member {
    pub endpoint: IrohEndpointId,
    signer: HybridSigningKeyPair,
    kem: MlKem768KeyPair,
    grant: Option<SpaceGrant>,
    workspaces: Vec<WorkspaceName>,
    /// What it says about its host. An earlier daemon says nothing.
    pub mount_support: Option<MountSupport>,
    /// Newest format of the shared data that it knows, if it says so.
    pub format: Option<u32>,
}

impl Member {
    /// What its daemon answers to `enroll-info`.
    pub fn enroll_info(&self) -> SpaceIpcResponse {
        SpaceIpcResponse::EnrollInfo {
            endpoint_id: self.endpoint,
            member_public_key: self.signer.public_key().clone(),
            mlkem768_encaps_key_b64: self.kem.encapsulation_key_b64(),
            mount_support: self.mount_support.clone(),
            format: self.format,
        }
    }
}

/// The task that answers the workers, until every Space of the test is gone.
struct Server(tokio::task::JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Bench {
    pub clock: Arc<FakeClock>,
    pub disk: Arc<InMemoryObjectStore>,
    workers: Arc<Workers>,
    server: Arc<Server>,
    bin: Arc<tempfile::TempDir>,
    /// The machine that has created the Space.
    pub machine: Arc<Machine>,
    pub root: DecodedKeyEnvelope,
    pub config: SpaceConfig,
}

fn new_machine(bin: &Path) -> Machine {
    let home = OpenHome::new();
    let machine = Machine { home };
    let config = format!(
        "[capabilities]\nenabled = [\"spaces\"]\nbin_dir = \"{}\"\n\
         [providers.mock]\nartifacts = {{ arm64 = {{}}, x86_64 = {{}} }}\n",
        bin.display()
    );
    fs::write(machine.path("config.toml"), config).unwrap();
    machine
}

impl Bench {
    pub async fn new() -> Self {
        let clock = Arc::new(FakeClock::new(SystemClock.now_unix()));
        let workers = Arc::new(Workers {
            disks: Mutex::default(),
            hook: Mutex::new(None),
            was_ended: AtomicBool::new(false),
            log: Log::default(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(Server(tokio::spawn(Arc::clone(&workers).serve(listener))));
        let bin = tempfile::tempdir_in("/tmp").unwrap();
        let script = bin.path().join("kleya-spaced");
        // One process, as a real worker is: a second one that starts while the signal of a test
        // arrives would outlive the others and keep their stderr open.
        let text = format!(
            "#!/bin/bash\nexec 3<>/dev/tcp/127.0.0.1/{port}\n\
             printf '%s\\n%s\\n' \"${{KLEYA_SPACES_DIR%/spaces}}\" \"$(cat)\" >&3\n\
             exec cat <&3\n"
        );
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(bin.path(), fs::Permissions::from_mode(0o700)).unwrap();

        let machine = Arc::new(new_machine(bin.path()));
        Self::init("alpha", clock, workers, server, Arc::new(bin), machine).await
    }

    /// Another Space of the same machine, in a bucket of its own.
    pub async fn sibling(&self, name: &str) -> Self {
        let (clock, workers) = (Arc::clone(&self.clock), Arc::clone(&self.workers));
        let (server, bin) = (Arc::clone(&self.server), Arc::clone(&self.bin));
        Self::init(name, clock, workers, server, bin, Arc::clone(&self.machine)).await
    }

    async fn init(
        name: &str,
        clock: Arc<FakeClock>,
        workers: Arc<Workers>,
        server: Arc<Server>,
        bin: Arc<tempfile::TempDir>,
        machine: Arc<Machine>,
    ) -> Self {
        let bucket = format!("{name}-bucket");
        let disk = Arc::new(InMemoryObjectStore::new(clock.clone()));
        let is_new = workers
            .disks
            .lock()
            .unwrap()
            .insert(bucket.clone(), Arc::clone(&disk));
        assert!(is_new.is_none(), "{name} is there already");
        let init = ["init", name, "--bucket", &bucket];
        machine.run(&init).await.exits(0);
        let read = |kind: &str| fs::read(machine.path(&format!("spaces/{name}.{kind}"))).unwrap();
        let config = serde_json::from_slice(&read("json")).unwrap();
        let envelope: KeyEnvelope = serde_json::from_slice(&read("key")).unwrap();
        let root = HybridSigningKeyPair::from_key_envelope(&envelope).unwrap();
        Self {
            clock,
            disk,
            workers,
            server,
            bin,
            machine,
            root,
            config,
        }
    }

    /// Put a shell script where `kleya` finds its programs.
    pub fn add_program(&self, name: &str, script: &str) {
        let path = self.bin.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Another machine that knows of no Space.
    pub fn new_host(&self) -> Machine {
        let machine = new_machine(self.bin.path());
        let dir = machine.path("spaces");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        machine
    }

    /// Another machine with the root key and without a copy of the access record.
    pub fn other_machine(&self) -> Machine {
        let machine = self.new_host();
        for name in ["spaces/alpha.json", "spaces/alpha.key"] {
            fs::copy(self.machine.path(name), machine.path(name)).unwrap();
        }
        machine
    }

    /// Decide about every later run of the worker with `hook`.
    pub fn before_each<F>(&self, hook: impl Fn(Turn) -> F + Send + Sync + 'static)
    where
        F: Future<Output = Fate> + Send + 'static,
    {
        self.workers.was_ended.store(false, Ordering::SeqCst);
        let hook: Hook = Arc::new(move |turn| -> Step { Box::pin(hook(turn)) });
        *self.workers.hook.lock().unwrap() = Some(hook);
    }

    /// Give the first later worker of `kind` this fate.
    pub fn once(&self, kind: &'static str, fate: Fate) {
        let is_first = Arc::new(AtomicBool::new(true));
        self.before_each(move |turn| {
            let hit = turn.kind == kind && is_first.swap(false, Ordering::SeqCst);
            async move {
                if hit {
                    fate
                } else {
                    Fate::Answer
                }
            }
        });
    }

    /// Let the first worker that changes the access record do so without learning it. `kleya` can
    /// look for the record afterwards, or no worker reaches the store any more.
    pub fn leave_unconfirmed(&self, can_look: bool) {
        let was_written = Arc::new(AtomicBool::new(false));
        self.before_each(move |turn| {
            let writes = turn.kind == "access-replace";
            let fate = match was_written.fetch_or(writes, Ordering::SeqCst) {
                false if writes => Fate::RefuseRepetition(1),
                true if !can_look => Fate::Offline,
                _ => Fate::Answer,
            };
            async move { fate }
        });
    }

    pub fn clear(&self) {
        *self.workers.hook.lock().unwrap() = None;
    }

    /// What the workers have written to stderr.
    pub fn worker_log(&self) -> String {
        String::from_utf8(self.workers.log.0.lock().unwrap().clone()).unwrap()
    }

    pub fn was_ended(&self) -> bool {
        self.workers.was_ended.load(Ordering::SeqCst)
    }

    pub fn keys(&self, key_id: KeyId) -> SpaceDomainKeys {
        SpaceDomainKeys::derive_from_master(&self.root.master_key, key_id)
    }

    pub async fn record(&self) -> Option<VerifiedAccess> {
        let stored = self.disk.get(s3_keys::access()).await.unwrap()?;
        let (id, root) = (&self.config.space_id, self.root.signer.public_key());
        Some(VerifiedAccess::decode(&stored.bytes, id, root).unwrap())
    }

    pub async fn state(&self) -> AccessState {
        let keys = self.keys(KeyId::FIRST);
        let Some(record) = self.record().await else {
            return AccessState::accept(None, &StoredAccess::Absent, None, &keys).state;
        };
        let heads = AccessHeads::join(None, Some(&record), &[], &keys);
        heads.single(&keys).unwrap()
    }

    pub async fn put(&self, key: &str, bytes: Vec<u8>) {
        let any = PutCondition::Unconditional;
        self.disk.put(key, bytes, any).await.unwrap();
    }

    pub async fn delete(&self, key: &str) {
        self.disk.delete(key).await.unwrap();
    }

    /// The bucket loses its access record. Machines keep their copies.
    pub async fn lose_record(&self) {
        self.delete(s3_keys::access()).await;
        assert!(self.record().await.is_none());
    }

    /// Keys, times and contents of all objects.
    pub async fn objects(&self) -> Vec<(String, u64, Vec<u8>)> {
        let mut objects = Vec::new();
        for meta in self.disk.list("").await.unwrap() {
            let object = self.disk.get(&meta.key).await.unwrap().unwrap();
            objects.push((meta.key, meta.stored_at_unix, object.bytes));
        }
        objects
    }

    /// Attach the Space on a new host.
    pub async fn member(&self) -> Member {
        let endpoint = IrohEndpointId::from_bytes(space_core::crypto::random_bytes().unwrap());
        self.member_at(endpoint).await
    }

    /// Attach the Space on the host whose endpoint is `endpoint`.
    pub async fn member_at(&self, endpoint: IrohEndpointId) -> Member {
        let mut member = Member {
            endpoint,
            signer: HybridSigningKeyPair::generate().unwrap(),
            kem: MlKem768KeyPair::generate().unwrap(),
            grant: None,
            workspaces: vec![],
            mount_support: None,
            format: Some(SPACE_FORMAT),
        };
        self.attach(&mut member).await;
        member
    }

    /// Give `member` a new grant in knowledge of the stored record, and store its presence.
    pub async fn attach(&self, member: &mut Member) {
        let ends = self.clock.now_unix() + DAY;
        member.grant = Some(self.grant(member, &[], None, ends).await);
        self.announce(member, self.state().await.key_id()).await;
    }

    /// Sign a grant for `member` in knowledge of the stored record.
    pub async fn grant(
        &self,
        member: &Member,
        workspaces: &[&str],
        site: Option<&str>,
        expires_at: u64,
    ) -> SpaceGrant {
        let names = workspaces.iter().map(|name| WorkspaceName::new(*name));
        let grant = sign_space_grant_at(
            site.map(|site| SiteLabel::new(site).unwrap()),
            &self.root.signer,
            &self.state().await,
            member.endpoint,
            member.signer.public_key().clone(),
            GrantRole::Writer,
            names.map(Result::unwrap).collect(),
            self.clock.now_unix() - 2 * DAY,
            expires_at,
        );
        grant.unwrap()
    }

    pub async fn announce(&self, member: &Member, key_id: KeyId) {
        // An earlier host says neither.
        let build = member.format.map(|format| HostBuild {
            revision: format!("build-of-{format}"),
            format,
        });
        let presence = sign_peer_presence(
            &member.signer,
            self.config.space_id,
            member.endpoint,
            member.grant.clone(),
            None,
            vec![],
            member.workspaces.clone(),
            key_id,
            member.kem.encapsulation_key_b64(),
            build,
            self.clock.now_unix(),
        );
        let keys = self.keys(key_id);
        let key = self.presence_key(member);
        let any = PutCondition::Unconditional;
        let presence = presence.unwrap();
        let store = self.disk.as_ref();
        let put = put_sealed(store, &keys, &key, PEER_PRESENCE_AAD, &presence, any);
        put.await.unwrap();
    }

    pub fn presence_key(&self, member: &Member) -> String {
        s3_keys::peer_presence(&self.keys(KeyId::FIRST), &member.endpoint)
    }

    pub fn lease_key(&self, workspace: &str) -> String {
        let workspace = WorkspaceName::new(workspace).unwrap();
        s3_keys::workspace_lease(&self.keys(KeyId::FIRST), &workspace)
    }

    /// Store a lease of `workspace` that `member` holds, under the keys of `key_id`.
    pub async fn lease_under(&self, member: &Member, workspace: &str, epoch: u64, key_id: KeyId) {
        let lease = sign_workspace_lease(
            &member.signer,
            self.config.space_id,
            WorkspaceName::new(workspace).unwrap(),
            Some(member.endpoint),
            Some(member.signer.public_key().clone()),
            epoch,
            LeaseMode::Strict,
            VcsMode::Git,
            empty_workspace_digest(),
            self.clock.now_unix(),
            member.grant.clone(),
        );
        let (keys, key) = (self.keys(key_id), self.lease_key(workspace));
        let any = PutCondition::Unconditional;
        let lease = lease.unwrap();
        let put = put_sealed(self.disk.as_ref(), &keys, &key, LEASE_AAD, &lease, any);
        put.await.unwrap();
    }

    pub async fn lease(&self, member: &Member, workspace: &str, epoch: u64) {
        let key_id = self.state().await.key_id();
        self.lease_under(member, workspace, epoch, key_id).await;
    }

    pub async fn stored_lease(&self, workspace: &str) -> Option<WorkspaceLease> {
        let key = self.lease_key(workspace);
        let stored = self.disk.get(&key).await.unwrap()?;
        let mut keys = self.keys(KeyId::FIRST);
        if let Some(record) = self.record().await {
            let known = record.record().replaces.iter().copied();
            let known = known.chain([record.key_id()]);
            let older = known.map(|id| (id, zeroize::Zeroizing::new(self.keys(id).k_obj_root)));
            keys.add_generations(older.collect());
        }
        open_record(&keys, &key, LEASE_AAD, &stored.bytes).ok()
    }

    /// Whether `member` finds the current keys in the stored record.
    pub async fn is_served(&self, member: &Member) -> bool {
        let (state, held) = (self.state().await, self.keys(KeyId::FIRST));
        let signing_key = member.signer.public_key();
        let keys = state.collect_keys(&held, &member.endpoint, signing_key, &member.kem);
        keys.is_ok_and(|keys| keys.k_obj_root == self.keys(state.key_id()).k_obj_root)
    }

    /// Whether the stored record ends the grant that `member` has.
    pub async fn is_ended(&self, member: &Member) -> bool {
        let grant = member.grant.as_ref().unwrap();
        self.state().await.revocations().ended_at(grant).is_some()
    }
}
