//! Garbage collection beside flushes, commits that cannot be confirmed, and the repair of
//! workspaces that have lost objects. The daemons and the worker are the real ones, and each
//! reaches one bucket in memory through a [`Line`] that a test can stop, delay or cut.

use super::{
    build_custom_attach_request, daemon_options, CancellationToken, FakeMounts, Node,
    SpaceAuthority, T0,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    access::AccessState,
    authority::{open_record, LEASE_AAD},
    crypto::{
        s3_keys, sign_snapshot_header, sign_space_grant, sign_space_manifest, AttachSubkeys,
        HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::{FakeClock, InMemoryObjectStore},
    limits::{GC_GRANT_TTL_SECONDS, IPC_VERSION_V1, RECORD_TIME_SKEW_SECONDS, SPACE_FORMAT},
    lost_files::SnapshotTree,
    merkle::{decode_snapshot, empty_workspace_digest, hash_directory, SnapshotBundle},
    model::{
        worker::{
            ConfirmedPlan, RecordFailureReason, RecoverPlan, RecoveredSource, WorkerLockAuthority,
            WorkerRequest, WorkerResponse,
        },
        Blake3Digest, GrantRole, InodeEntry, InodePayload, IrohEndpointId, KeyId, LeaseMark,
        LeaseMode, LocalStoreRecord, SharedSlice, SliceKind, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, VcsMode, WorkspaceFlushState, WorkspaceLease, WorkspaceName,
    },
    packlet::{decode_full_packlet, PackletBuilder},
    ports::{Clock, Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    snapshot_parts::seal_snapshot,
    Result, SpaceError,
};
use space_daemon::{
    records::put_sealed,
    run::{self, RunningDaemon},
    worker::execute_worker,
};
use space_nfs::{
    proto::{access3, CreateHow3, SAttr3},
    SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;

mod access;
mod artifacts;
mod attribute_files;
mod background;
mod beside;
mod claims;
#[cfg(target_os = "linux")]
mod copies;
mod costs;
mod endings;
mod flush;
mod formats;
mod gc;
mod heartbeats;
mod kept;
mod names;
mod narrow;
mod orders;
mod parts;
mod publishing;
mod quarantines;
mod recover;
mod recover_shared;
mod shared;

const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;

/// Files of a tree by their path.
pub type Files = BTreeMap<String, Vec<u8>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Get,
    /// Read of the access record if it has changed, which also gives the store's time.
    Access,
    Range,
    Put,
    Delete,
    List,
}

/// Replace the content of the file `name` in `directory`.
async fn write_in(
    vfs: &SpaceVfs,
    directory: u64,
    name: &str,
    bytes: &[u8],
) -> std::result::Result<(), space_nfs::proto::NfsStat3> {
    let how = CreateHow3::Unchecked(SAttr3 {
        mode: Some(0o644),
        size: Some(0),
        ..SAttr3::default()
    });
    let file = vfs
        .create(directory, name, how)
        .await
        .map_err(|err| err.0)?;
    vfs.write(file.ino, 0, bytes).await.map_err(|err| err.0)?;
    Ok(())
}

/// What was read from a store, or `None` if it was locked by then. No other failure is expected.
fn if_open<T>(vfs: &SpaceVfs, read: Result<T>) -> Option<T> {
    match read {
        Err(_) if vfs.store().is_locked() => None,
        read => Some(read.unwrap()),
    }
}

/// One request, before it reaches the bucket. The first of a line has number 0.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    number: usize,
    op: Op,
    key: String,
}

impl Request {
    fn is(&self, op: Op, prefix: &str) -> bool {
        self.op == op && self.key.starts_with(prefix)
    }
}

/// What becomes of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Go,
    /// It never reaches the bucket.
    Fail,
    /// It takes effect, but its answer is lost.
    LoseAnswer,
    /// It takes effect, and the store refuses its repetition by the client.
    RefuseRepetition,
    /// It takes effect at once, and its answer comes after this many seconds.
    AnswerAfter(u64),
}

type Step = Pin<Box<dyn Future<Output = Act> + Send>>;
type Hook = Arc<dyn Fn(Request) -> Step + Send + Sync>;

/// Connection of one daemon or worker to the bucket.
struct Line {
    disk: Arc<InMemoryObjectStore>,
    hook: Mutex<Option<Hook>>,
    log: Mutex<Vec<Request>>,
}

impl Line {
    /// Decide about every later request with `hook`, and number them from 0 again.
    fn before_each<F>(&self, hook: impl Fn(Request) -> F + Send + Sync + 'static)
    where
        F: Future<Output = Act> + Send + 'static,
    {
        self.log.lock().unwrap().clear();
        let hook: Hook = Arc::new(move |request| -> Step { Box::pin(hook(request)) });
        *self.hook.lock().unwrap() = Some(hook);
    }

    /// Do `action` before request `number` and let every request through.
    fn before<F>(&self, number: usize, action: impl FnOnce() -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let action = Mutex::new(Some(action));
        self.before_each(move |request| {
            let due = request.number == number;
            let action = due.then(|| action.lock().unwrap().take()).flatten();
            let action = action.map(|action| action());
            async move {
                if let Some(action) = action {
                    action.await;
                }
                Act::Go
            }
        });
    }

    fn clear(&self) {
        *self.hook.lock().unwrap() = None;
        self.log.lock().unwrap().clear();
    }

    fn requests(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    fn count(&self, op: Op, prefix: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|request| request.is(op, prefix)).count()
    }

    async fn pass<T>(
        &self,
        op: Op,
        key: &str,
        request: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        let entry = {
            let mut log = self.log.lock().unwrap();
            let entry = Request {
                number: log.len(),
                op,
                key: key.to_owned(),
            };
            log.push(entry.clone());
            entry
        };
        let hook = self.hook.lock().unwrap().clone();
        let act = match hook {
            Some(hook) => hook(entry).await,
            None => Act::Go,
        };
        let cut = || SpaceError::storage("test", std::io::Error::other("connection cut"));
        match act {
            Act::Go => request.await,
            Act::Fail => Err(cut()),
            Act::LoseAnswer => request.await.and(Err(cut())),
            Act::RefuseRepetition => {
                let key = key.to_owned();
                request
                    .await
                    .and(Err(SpaceError::PreconditionFailed { key }))
            }
            Act::AnswerAfter(seconds) => {
                let answer = request.await;
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                answer
            }
        }
    }
}

#[async_trait::async_trait]
impl ObjectStore for Line {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.pass(Op::Get, key, self.disk.get(key)).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.pass(Op::Get, key, self.disk.get_record(key)).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        let request = self.disk.get_if_changed(key, etag);
        self.pass(Op::Access, key, request).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        let request = self.disk.get_range(key, start, end);
        self.pass(Op::Range, key, request).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let request = self.disk.put(key, body, condition);
        self.pass(Op::Put, key, request).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.pass(Op::Delete, key, self.disk.delete(key)).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.pass(Op::List, prefix, self.disk.list(prefix)).await
    }
}

/// Options of `kleya space recover --ws`.
#[derive(Debug, Clone, Copy, Default)]
struct Options {
    mark: Option<LeaseMark>,
    accept_loss: bool,
}

/// Snapshot that a test puts into the bucket itself. All its files are in the root directory
/// and make one chunk each. Their names are in order.
#[derive(Clone)]
struct Draft<'a> {
    ws: &'a WorkspaceName,
    epoch: u64,
    created_at: u64,
    grant_until: u64,
    files: &'a [(&'a str, &'a [u8])],
}

/// One Space with its bucket, its root key, and an operator's machine without marks.
struct Lab {
    /// Time of the bucket and of every host.
    clock: Arc<FakeClock>,
    disk: Arc<InMemoryObjectStore>,
    auth: SpaceAuthority,
    ws: WorkspaceName,
    operator: TempDir,
    /// Master Key of the Space.
    master: [u8; 32],
    /// Keys of every generation that a test has seen, to look into the bucket.
    seen: Mutex<SpaceDomainKeys>,
    /// Those generations, the newest last.
    generations: Mutex<Vec<KeyId>>,
}

impl Lab {
    async fn new(seed: u8) -> Arc<Self> {
        let clock = Arc::new(FakeClock::new(T0));
        let disk = InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let auth = SpaceAuthority::new("alpha", seed);
        let lab = Self {
            clock,
            disk: Arc::new(disk),
            master: [seed; 32],
            seen: Mutex::new(auth.keys.clone()),
            generations: Mutex::new(vec![KeyId::FIRST]),
            auth,
            ws: WorkspaceName::new("agent-1").unwrap(),
            operator: super::short_tmp(),
        };
        lab.put_manifest(vec![]).await;
        Arc::new(lab)
    }

    /// Store the manifest of the Space with these patterns of files that no snapshot has. The
    /// default ones apply if there are none.
    async fn put_manifest(&self, ignore: Vec<String>) {
        let (root, keys) = (&self.auth.root, &self.auth.keys);
        let name = self.auth.config.space_name.clone();
        let manifest = sign_space_manifest(root, keys, name, VcsMode::Git, T0, ignore).unwrap();
        let (key, aad) = (s3_keys::manifest(), b"kleya-space-manifest-v1");
        let any = PutCondition::Unconditional;
        put_sealed(self.disk.as_ref(), keys, key, aad, &manifest, any)
            .await
            .unwrap();
    }

    fn line(&self) -> Arc<Line> {
        Arc::new(Line {
            disk: Arc::clone(&self.disk),
            hook: Mutex::new(None),
            log: Mutex::new(Vec::new()),
        })
    }

    async fn host(self: &Arc<Self>) -> Host {
        let mut host = self.idle_host().await;
        Box::pin(host.start()).await;
        host
    }

    /// A host whose daemon does not run yet.
    async fn idle_host(self: &Arc<Self>) -> Host {
        Host {
            lab: Arc::clone(self),
            node: Box::pin(Node::new()).await,
            line: self.line(),
            daemon: None,
            beats_by_itself: false,
            limited_to: Vec::new(),
            mountpoint: None,
            mounts: Arc::default(),
            format: SPACE_FORMAT,
        }
    }

    fn seen(&self) -> SpaceDomainKeys {
        self.seen.lock().unwrap().clone()
    }

    fn lease_key(&self, ws: &WorkspaceName) -> String {
        s3_keys::workspace_lease(&self.auth.keys, ws)
    }

    async fn stored_lease(&self) -> Option<WorkspaceLease> {
        let key = self.lease_key(&self.ws);
        let stored = self.disk.get(&key).await.unwrap()?;
        open_record(&self.seen(), &key, LEASE_AAD, &stored.bytes).ok()
    }

    async fn keys(&self, prefix: &str) -> Vec<String> {
        let listed = self.disk.list(prefix).await.unwrap();
        listed.into_iter().map(|meta| meta.key).collect()
    }

    async fn delete(&self, key: &str) {
        self.disk.delete(key).await.unwrap();
    }

    async fn files_of(&self, digest: &Blake3Digest) -> std::result::Result<Files, String> {
        files_of(self.disk.as_ref(), &self.seen(), digest).await
    }

    /// Every chunk in the bucket.
    async fn chunks(&self) -> BTreeMap<Blake3Digest, Vec<u8>> {
        chunks_in(self.disk.as_ref(), &self.seen()).await
    }

    /// Whether other hosts accept the time of the stored lease.
    async fn lease_is_in_time(&self) -> bool {
        let Some(lease) = self.stored_lease().await else {
            return true;
        };
        let listed = self.disk.list(&self.lease_key(&self.ws)).await.unwrap();
        let age = listed[0].stored_at_unix.abs_diff(lease.updated_at);
        age <= RECORD_TIME_SKEW_SECONDS
    }

    /// Say what is missing if others accept the stored lease and its snapshot is not complete.
    async fn check_committed(&self) -> std::result::Result<(), String> {
        if self.stored_lease().await.is_none() || !self.lease_is_in_time().await {
            return Ok(());
        }
        self.committed_files().await.map(drop)
    }

    /// Files of the snapshot that the stored lease names.
    async fn committed_files(&self) -> std::result::Result<Files, String> {
        let lease = self.stored_lease().await.ok_or("no lease")?;
        self.files_of(&lease.root_snapshot).await
    }

    /// Key of a packlet that holds the only chunk of `content`.
    async fn packlet_with(&self, content: &[u8]) -> String {
        let chunk = Blake3Digest::hash(content);
        for key in self.keys("packlets/").await {
            let bytes = self.disk.get(&key).await.unwrap().unwrap().bytes;
            let packlet = decode_full_packlet(&self.seen(), &bytes).unwrap();
            if packlet.chunks.iter().any(|(digest, _)| *digest == chunk) {
                return key;
            }
        }
        panic!("no packlet holds {chunk}");
    }

    /// Store a snapshot as a flush would, without naming it anywhere.
    async fn put_snapshot(&self, draft: &Draft<'_>) -> Blake3Digest {
        let mut entries = Vec::new();
        let mut packed = BTreeSet::new();
        for (name, bytes) in draft.files {
            let blake3 = Blake3Digest::hash(bytes);
            entries.push(InodeEntry {
                name: (*name).to_owned(),
                mode: 0o644,
                size: bytes.len() as u64,
                mtime_ns: 1,
                payload: InodePayload::SingleChunk { blake3 },
            });
            if !packed.insert(blake3) {
                continue;
            }
            let mut packlet = PackletBuilder::new();
            packlet.push_chunk(blake3, bytes.to_vec()).unwrap();
            let packlet = packlet.finish(&self.auth.keys).unwrap();
            let key = s3_keys::packlet(&packlet.packlet_blake3);
            let any = PutCondition::Unconditional;
            self.disk.put(&key, packlet.bytes, any).await.unwrap();
        }
        let root_tree = hash_directory(&entries).unwrap();
        let signer = HybridSigningKeyPair::from_seeds([0x41; 32], [0x42; 32]).unwrap();
        let author = IrohEndpointId::from_bytes([0x43; 32]);
        let (root, access) = (&self.auth.root, &self.auth.access);
        let public = signer.public_key().clone();
        let (from, until) = (T0 - 10, draft.grant_until);
        let role = GrantRole::Writer;
        let grant =
            sign_space_grant(root, access, author, public, role, vec![], from, until).unwrap();
        let tree = SnapshotTree {
            roots: root_tree.into(),
            directories: BTreeMap::from([(root_tree, entries)]),
            manifests: BTreeMap::new(),
        };
        let sealed = seal_snapshot(&self.auth.keys, &tree, |content| {
            sign_snapshot_header(
                &signer,
                self.auth.config.space_id,
                SliceKind::LeasedWorkspace,
                Some(draft.ws.clone()),
                draft.epoch,
                1,
                None,
                content,
                draft.created_at,
                author,
                Some(grant.clone()),
            )
        });
        super::put_sealed_snapshot(self.disk.as_ref(), sealed.unwrap()).await
    }

    /// Draft of a snapshot of the lab's workspace that passes every rule now.
    fn draft<'a>(&'a self, epoch: u64, files: &'a [(&'a str, &'a [u8])]) -> Draft<'a> {
        let created_at = self.clock.now_unix();
        Draft {
            ws: &self.ws,
            epoch,
            created_at,
            grant_until: created_at + DAY,
            files,
        }
    }

    fn subkeys(&self) -> Box<AttachSubkeys> {
        Box::new(AttachSubkeys {
            domain_keys: self.auth.keys.clone(),
            root_public_key: self.auth.root.public_key().clone(),
            s3_credentials: None,
        })
    }

    fn lock(&self, workspaces: Vec<WorkspaceName>) -> Box<WorkerLockAuthority> {
        self.lock_of(&self.auth.access, workspaces)
    }

    /// Authority of the kind that `kleya` mints for one run of the worker.
    fn lock_of(
        &self,
        access: &AccessState,
        workspaces: Vec<WorkspaceName>,
    ) -> Box<WorkerLockAuthority> {
        let (ml_seed, ed_seed) = ([0x31; 32], [0x32; 32]);
        let key = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let member = IrohEndpointId::from_bytes([0x33; 32]);
        let (root, public) = (&self.auth.root, key.public_key().clone());
        let (now, role) = (self.clock.now_unix(), GrantRole::Writer);
        let until = now + GC_GRANT_TTL_SECONDS;
        let grant = sign_space_grant(root, access, member, public, role, workspaces, now, until);
        Box::new(WorkerLockAuthority {
            member,
            workspace: self.ws.clone(),
            mldsa65_seed_b64: B64.encode(ml_seed),
            ed25519_seed_b64: B64.encode(ed_seed),
            grant: grant.unwrap(),
        })
    }

    async fn gc_over(&self, line: &Arc<Line>, dry_run: bool) -> Result<Collected> {
        let request = WorkerRequest::Gc {
            config: Box::new(self.auth.config.clone()),
            subkeys: self.subkeys(),
            dry_run,
            lock: (!dry_run).then(|| self.lock(vec![])),
        };
        let store = Arc::clone(line) as Arc<dyn ObjectStore>;
        let response = execute_worker(request, Some(store), self.operator.path()).await?;
        Ok(Collected::from(response))
    }

    /// Run a collection to its end, and let the lock that it released expire.
    async fn gc(&self) -> Result<Collected> {
        let collected = self.gc_over(&self.line(), false).await;
        self.clock.advance(1);
        collected
    }

    async fn recover_check(&self) -> Vec<(String, RecordFailureReason)> {
        let request = WorkerRequest::RecoverCheck {
            config: Box::new(self.auth.config.clone()),
            subkeys: self.subkeys(),
        };
        let store = self.line() as Arc<dyn ObjectStore>;
        let state = self.operator.path();
        match execute_worker(request, Some(store), state).await.unwrap() {
            WorkerResponse::RecoverReport { failures, .. } => {
                failures.into_iter().map(|f| (f.key, f.reason)).collect()
            }
            other => panic!("expected recover-report, got {other:?}"),
        }
    }

    /// One run of the worker for `recover --ws`, on the machine whose state is in `state`.
    async fn ask_over(
        &self,
        line: &Arc<Line>,
        state: &Path,
        options: Options,
        apply: Option<ConfirmedPlan>,
    ) -> Result<WorkerResponse> {
        let request = WorkerRequest::RecoverLease {
            config: Box::new(self.auth.config.clone()),
            subkeys: self.subkeys(),
            authority: self.lock(vec![self.ws.clone()]),
            mark: options.mark,
            accept_loss: options.accept_loss,
            apply,
        };
        let store = Arc::clone(line) as Arc<dyn ObjectStore>;
        Box::pin(execute_worker(request, Some(store), state)).await
    }

    async fn ask(&self, options: Options, apply: Option<ConfirmedPlan>) -> Result<WorkerResponse> {
        let state = self.operator.path();
        self.ask_over(&self.line(), state, options, apply).await
    }

    /// Make a plan and carry it out, as an operator who answers yes at once.
    async fn repair(&self, options: Options) -> Result<WorkerResponse> {
        match self.ask(options, None).await? {
            WorkerResponse::RecoverPlan(plan) => {
                let repaired = self.ask(options, Some(plan.confirmed())).await;
                self.clock.advance(1);
                repaired
            }
            response => Ok(response),
        }
    }

    /// Everything in the bucket, to undo damage with [`Lab::restore`].
    async fn backup(&self) -> Vec<(ObjectMeta, Vec<u8>)> {
        let mut objects = Vec::new();
        for meta in self.disk.list("").await.unwrap() {
            let object = self.disk.get(&meta.key).await.unwrap().unwrap();
            objects.push((meta, object.bytes));
        }
        objects
    }

    async fn restore(&self, backup: &[(ObjectMeta, Vec<u8>)]) {
        for key in self.keys("").await {
            self.delete(&key).await;
        }
        for (meta, bytes) in backup {
            self.put_back(meta, bytes).await;
        }
    }

    async fn put_back(&self, meta: &ObjectMeta, bytes: &[u8]) {
        let (key, any) = (&meta.key, PutCondition::Unconditional);
        self.disk.put(key, bytes.to_vec(), any).await.unwrap();
        self.disk.set_stored_at(key, meta.stored_at_unix).unwrap();
    }

    /// Plan on the operator's machine. The lease must fail.
    async fn plan(&self, options: Options) -> RecoverPlan {
        into_plan(self.ask(options, None).await.unwrap())
    }
}

/// Read every file of a stored snapshot, or say what is missing. This does not use the code under
/// test beyond decoding single objects.
pub async fn files_of(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    digest: &Blake3Digest,
) -> std::result::Result<Files, String> {
    if *digest == empty_workspace_digest() {
        return Ok(Files::new());
    }
    let top = listing_of(store, keys, digest).await?;
    let part = top.header.files_part.ok_or("no list of the files")?;
    let files = listing_of(store, keys, &part).await?;
    if files.header.root_tree != top.header.root_tree {
        return Err("the list of the files is another one".into());
    }
    let chunks = chunks_in(store, keys).await;
    // The others have to be there as well.
    linked_files_of(store, keys, digest).await?;
    read_files(&files, &files.header.root_tree, &chunks)
}

/// Read every file that a stored snapshot contributes, or say what is missing.
pub async fn linked_files_of(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    digest: &Blake3Digest,
) -> std::result::Result<Files, String> {
    let top = listing_of(store, keys, digest).await?;
    let chunks = chunks_in(store, keys).await;
    let mut files = Files::new();
    if let Some(listed) = &top.header.listed_tree {
        files = read_files(&top, listed, &chunks)?;
    }
    for part in &top.header.parts {
        let part = listing_of(store, keys, part).await?;
        assert!(part.header.is_part);
        for (path, content) in read_files(&part, &part.header.root_tree, &chunks)? {
            assert_eq!(files.insert(path, content), None, "one file in two parts");
        }
    }
    Ok(files)
}

/// Objects of a snapshot without a contribution: itself, and the list of the files.
pub const SNAPSHOT_OBJECTS: usize = 2;

/// One object of a stored snapshot.
pub async fn listing_of(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    digest: &Blake3Digest,
) -> std::result::Result<SnapshotBundle, String> {
    let key = s3_keys::snapshot(digest);
    let object = store.get(&key).await.unwrap();
    let bytes = object.ok_or_else(|| format!("{key} is gone"))?.bytes;
    decode_snapshot(keys, &bytes).map_err(|e| e.to_string())
}

async fn chunks_in(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
) -> BTreeMap<Blake3Digest, Vec<u8>> {
    let mut chunks = BTreeMap::new();
    for packlet in store.list("packlets/").await.unwrap() {
        let bytes = store.get(&packlet.key).await.unwrap().unwrap().bytes;
        if let Ok(packlet) = decode_full_packlet(keys, &bytes) {
            chunks.extend(packlet.chunks);
        }
    }
    chunks
}

fn into_plan(response: WorkerResponse) -> RecoverPlan {
    match response {
        WorkerResponse::RecoverPlan(plan) => *plan,
        other => panic!("expected recover-plan, got {other:?}"),
    }
}

/// Epoch, snapshot, source and number of files left out in a `lease-recovered` reply.
fn into_recovered(response: WorkerResponse) -> (u64, Blake3Digest, RecoveredSource, u64) {
    match response {
        WorkerResponse::LeaseRecovered {
            epoch,
            root_snapshot,
            source,
            files_left_out,
            ..
        } => (epoch, root_snapshot, source, files_left_out),
        other => panic!("expected lease-recovered, got {other:?}"),
    }
}

/// Fields of a `gc-report` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Collected {
    snapshots: Vec<Blake3Digest>,
    packlets: Vec<Blake3Digest>,
    retained_recent: u64,
    deleted: u64,
}

impl From<WorkerResponse> for Collected {
    fn from(response: WorkerResponse) -> Self {
        match response {
            WorkerResponse::GcReport {
                unreferenced_snapshots,
                unreferenced_packlets,
                retained_recent,
                deleted,
                ..
            } => Self {
                snapshots: unreferenced_snapshots,
                packlets: unreferenced_packlets,
                retained_recent,
                deleted,
            },
            other => panic!("expected gc-report, got {other:?}"),
        }
    }
}

fn read_files(
    bundle: &SnapshotBundle,
    root: &Blake3Digest,
    chunks: &BTreeMap<Blake3Digest, Vec<u8>>,
) -> std::result::Result<Files, String> {
    let mut files = Files::new();
    let mut open = vec![(*root, String::new())];
    while let Some((directory, prefix)) = open.pop() {
        for entry in &bundle.directories[&directory] {
            let path = format!("{prefix}{}", entry.name);
            let wanted = match &entry.payload {
                InodePayload::Dir { children_blake3 } => {
                    open.push((*children_blake3, format!("{path}/")));
                    continue;
                }
                InodePayload::Inline { data_b64 } => {
                    files.insert(path, B64.decode(data_b64).unwrap());
                    continue;
                }
                InodePayload::Symlink { .. } => continue,
                InodePayload::SingleChunk { blake3 } => vec![*blake3],
                InodePayload::Chunked { manifest_blake3 } => {
                    let manifest = &bundle.manifests[manifest_blake3];
                    manifest.iter().map(|chunk| chunk.blake3).collect()
                }
            };
            let mut bytes = Vec::new();
            for digest in wanted {
                let chunk = chunks.get(&digest);
                bytes.extend(chunk.ok_or_else(|| format!("a chunk of {path} is gone"))?);
            }
            files.insert(path, bytes);
        }
    }
    Ok(files)
}

/// One Node that runs `kleya-spaced`. Paths start with the name of the workspace.
struct Host {
    lab: Arc<Lab>,
    node: Node,
    line: Arc<Line>,
    daemon: Option<RunningDaemon>,
    /// Whether the daemon checks its leases without being asked to.
    beats_by_itself: bool,
    /// Workspaces that its grants name. If there are none, they are for everything.
    limited_to: Vec<WorkspaceName>,
    /// Where it says that the Space is mounted. Without that it shows no contributions.
    mountpoint: Option<String>,
    mounts: Arc<FakeMounts>,
    /// Newest format of the shared data that its daemon knows.
    format: u32,
}

impl Host {
    fn daemon(&self) -> &RunningDaemon {
        self.daemon.as_ref().unwrap()
    }

    /// Start the daemon without attaching the Space.
    fn spawn(&mut self) {
        let store = Arc::clone(&self.line) as Arc<dyn ObjectStore>;
        let clock = Arc::clone(&self.lab.clock) as Arc<dyn Clock>;
        let (run_dir, state) = (&self.node.kleyad.run_dir, self.node.state_dir());
        let mounts = Arc::new(FakeMounts::default());
        self.mounts = Arc::clone(&mounts);
        let mut options = daemon_options("alpha", (run_dir, &state), store, clock, mounts);
        options.heartbeats_on_request = !self.beats_by_itself;
        options.space_format = self.format;
        self.daemon = Some(run::start(options, CancellationToken::new()).unwrap());
    }

    /// Start the daemon and attach the Space with a grant of the first generation.
    async fn start(&mut self) {
        self.spawn();
        assert_eq!(self.deliver_grant().await, SpaceIpcResponse::Ok);
    }

    /// Attach the Space with a new grant.
    async fn deliver_grant(&self) -> SpaceIpcResponse {
        let ipc_version = IPC_VERSION_V1;
        let enroll = self.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let now = self.lab.clock.now_unix();
        let (role, until) = (GrantRole::Writer, now + 400 * DAY);
        let auth = &self.lab.auth;
        let named = self.limited_to.clone();
        let mut attach = build_custom_attach_request(auth, &enroll, role, named, now, until);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut attach
        {
            *mountpoint = mountpoint.take().or_else(|| self.mountpoint.clone());
            *headless = mountpoint.is_none();
        }
        self.ipc(attach).await
    }

    async fn ipc(&self, request: SpaceIpcRequest) -> SpaceIpcResponse {
        Box::pin(self.daemon().daemon().handle_ipc(request)).await.0
    }

    /// End the daemon without letting it store anything. The local store stays, as after a crash.
    async fn crash(&mut self) {
        // A daemon that is stopped tries to flush, which a crashed one cannot.
        self.line.before_each(|_| async { Act::Fail });
        self.daemon.take().unwrap().shutdown().await.unwrap();
        self.line.clear();
    }

    /// Crash and lose the local store, but not the lease marks.
    async fn crash_and_lose_the_store(&mut self) {
        self.crash().await;
        let space = &self.lab.auth.config.space_name;
        let store = LocalStoreRecord::store_dir(&self.node.state_dir(), space);
        if store.exists() {
            std::fs::remove_dir_all(store).unwrap();
        }
    }

    /// Lose the local store, start again and take the workspace. All its files are then
    /// unmodified ones that come from the bucket.
    async fn rehydrate(&mut self) {
        self.crash_and_lose_the_store().await;
        self.start().await;
        self.hold(true).await;
    }

    async fn stop(mut self) {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown().await.unwrap();
        }
        self.node.kleyad.stop().await;
    }

    async fn attach(&self, ws: &WorkspaceName, takeover: bool) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
            mode: Some(LeaseMode::Optimistic),
            takeover,
        })
        .await
    }

    /// Attach the workspace of the lab. If this host still lists it, but another one has taken
    /// it, the first request only quarantines the local tree, and the second takes it back.
    async fn attach_again(&self, takeover: bool) -> SpaceIpcResponse {
        let listed = self.leased().await.contains(&self.lab.ws);
        let attached = self.attach(&self.lab.ws, takeover).await;
        let code = SpaceIpcErrorCode::Fenced;
        let fenced = matches!(&attached, SpaceIpcResponse::Error { code: c, .. } if *c == code);
        if !(listed && fenced) {
            return attached;
        }
        assert!(!self.leased().await.contains(&self.lab.ws));
        self.attach(&self.lab.ws, takeover).await
    }

    /// Attach the workspace of the lab, which must succeed.
    async fn hold(&self, takeover: bool) {
        let attached = self.attach_again(takeover).await;
        assert_eq!(attached, SpaceIpcResponse::Ok);
    }

    async fn unmount(&self) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline: false,
            discard: false,
        })
        .await
    }

    async fn leased(&self) -> Vec<WorkspaceName> {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status {
                leased_workspaces, ..
            } => leased_workspaces,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// Whether the workspace of the lab is in the lease list of this host.
    async fn holds(&self) -> bool {
        self.leased().await.contains(&self.lab.ws)
    }

    /// The files at the top of each quarantined tree.
    async fn quarantined_files(&self) -> Vec<Files> {
        let trees = self.quarantined_if_active().await;
        trees.expect("the Space is attached")
    }

    /// The same, or `None` if the Space is suspended or was while this looked.
    async fn quarantined_if_active(&self) -> Option<Vec<Files>> {
        let vfs = self.daemon().daemon().vfs().await?;
        let Some(all) = if_open(&vfs, vfs.lookup_rel_path("ws/.quarantine"))? else {
            return Some(Vec::new());
        };
        let mut trees = Vec::new();
        for (tree, inode) in if_open(&vfs, vfs.store().get_dirents(all))? {
            let mut kept = Files::new();
            for (name, _) in if_open(&vfs, vfs.store().get_dirents(inode))? {
                let path = format!(".quarantine/{tree}/{name}");
                kept.extend(self.read(&path).await.map(|bytes| (name, bytes)));
            }
            trees.push(kept);
        }
        Some(trees)
    }

    /// Flush state of the workspace of the lab, if it is held or fenced here.
    async fn state(&self) -> Option<WorkspaceFlushState> {
        let ipc_version = IPC_VERSION_V1;
        let answer = self.ipc(SpaceIpcRequest::Status { ipc_version }).await;
        let SpaceIpcResponse::Status { durability, .. } = answer else {
            panic!("expected a status, got {answer:?}");
        };
        let workspaces = durability.unwrap().workspaces;
        let status = workspaces.iter().find(|w| w.workspace == self.lab.ws);
        status.map(|status| status.state)
    }

    /// Whether the workspace of the lab cannot be edited here, for example because it was lost
    /// and its edits are not in quarantine yet.
    async fn is_read_only(&self) -> bool {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let root = self.find(self.lab.ws.as_str()).await.unwrap();
        let (allowed, _) = vfs.access(root, access3::MODIFY).unwrap();
        allowed == 0
    }

    async fn flush(&self) -> Result<Blake3Digest> {
        let daemon = self.daemon().daemon();
        Box::pin(daemon.flush_workspace(&self.lab.ws)).await
    }

    /// Check the leases for which that is due. Returns how many those were.
    async fn heartbeat(&self) -> usize {
        Box::pin(self.daemon().daemon().heartbeat()).await
    }

    async fn find(&self, path: &str) -> Option<u64> {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        vfs.lookup_rel_path(&format!("ws/{path}")).unwrap()
    }

    /// Inode of the directory that holds `path`, which is created if there is none.
    async fn directory_of<'p>(&self, path: &'p str) -> (u64, &'p str) {
        let (directory, name) = path.rsplit_once('/').unwrap();
        if let Some(inode) = self.find(directory).await {
            return (inode, name);
        }
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let (parent, new) = directory.rsplit_once('/').unwrap();
        let parent = self.find(parent).await.unwrap();
        let attributes = SAttr3 {
            mode: Some(0o755),
            ..SAttr3::default()
        };
        let made = vfs.mkdir(parent, new, attributes).unwrap();
        (made.ino, name)
    }

    async fn write(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let (directory, name) = self.directory_of(path).await;
        write_in(&vfs, directory, name, bytes).await.unwrap();
    }

    /// Write `bytes` over the beginning of a file that is there, which is never empty meanwhile.
    async fn overwrite(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let file = vfs.lookup_rel_path(&format!("ws/{path}")).unwrap();
        let written = vfs.write(file.unwrap(), 0, bytes).await;
        assert!(written.is_ok(), "{path}: {written:?}");
    }

    async fn read(&self, path: &str) -> Option<Vec<u8>> {
        let vfs = self.daemon().daemon().vfs().await?;
        let inode = if_open(&vfs, vfs.lookup_rel_path(&format!("ws/{path}")))??;
        let read = vfs.read(inode, 0, 1 << 20).await.ok()?;
        assert!(read.eof);
        Some(read.data)
    }

    async fn rename(&self, from: &str, to: &str) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let (from_directory, from_name) = self.directory_of(from).await;
        let (to_directory, to_name) = self.directory_of(to).await;
        vfs.rename(from_directory, from_name, to_directory, to_name)
            .unwrap();
    }

    async fn remove(&self, path: &str) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let (directory, name) = self.directory_of(path).await;
        vfs.remove(directory, name).await.unwrap();
    }
}

/// Content of 5,000 bytes, which makes one chunk. Each `seed` gives another one.
fn content(seed: u64) -> Vec<u8> {
    let words = (0..625).map(|n: u64| (seed * 1_000 + n).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    words.flat_map(u64::to_le_bytes).collect()
}

fn files(entries: &[(&str, &[u8])]) -> Files {
    let entries = entries.iter();
    entries
        .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
        .collect()
}

/// Assert that `response` is an error with code `io` and return its message.
fn io_error(response: SpaceIpcResponse) -> String {
    match response {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        } => reason,
        other => panic!("expected an io error, got {other:?}"),
    }
}
