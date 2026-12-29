//! Clients that change files through the server, and know what they have been told.

use super::{
    log::Dice,
    support::{private_dir, Attrs, RpcClient},
};
use space_core::model::SpaceName;
use space_nfs::{
    proto::{nfs_proc, FILE_SYNC, NFS_PROGRAM, UNSTABLE},
    xdr::{XdrReader, XdrWriter},
    ColdReadPolicy, EncryptedLocalStore, NfsAddress, NfsEndpoint, NfsServer, NfsServerHandle,
    OfflineChunkHydrator, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc,
    },
};
use tokio::task::JoinSet;

const CLIENTS: usize = 6;
/// Names that each client uses again and again.
const NAMES: usize = 6;
const WRITE_BYTES_MAX: usize = 150_000;
const FILE_BYTES_MAX: usize = 400_000;
const KEY: [u8; 32] = [7; 32];

/// Files of a client by name.
type Files = BTreeMap<String, Vec<u8>>;
/// Digest of the name and the content of each file.
type Digests = BTreeMap<String, blake3::Hash>;
/// For each client, the number of the last change that it was told is stable.
pub type Told = Vec<usize>;

fn digests(files: &Files) -> Digests {
    let digest = |(name, content): (&String, &Vec<u8>)| (name.clone(), blake3::hash(content));
    files.iter().map(digest).collect()
}

fn dir_name(client: usize) -> String {
    format!("client-{client}")
}

fn open(store: &Path) -> space_core::Result<Arc<SpaceVfs>> {
    let store = EncryptedLocalStore::open(store, KEY, 1 << 20)?;
    let name = SpaceName::new("alpha")?;
    let hydrator = Arc::new(OfflineChunkHydrator);
    let policy = ColdReadPolicy::default();
    SpaceVfs::new(name, Arc::new(store), hydrator, policy).map(Arc::new)
}

pub struct Workload {
    server: NfsServerHandle,
    running: JoinSet<(usize, Vec<Digests>)>,
    told: Arc<Vec<AtomicUsize>>,
    stop: Arc<AtomicBool>,
    _sockets: tempfile::TempDir,
}

impl Workload {
    pub async fn start(store: &Path, seed: u64) -> Self {
        let vfs = open(store).unwrap();
        let sockets = private_dir();
        let endpoint = NfsEndpoint::UnixSocket(sockets.path().join("nfs.sock"));
        let server = NfsServer::bind(endpoint, vfs).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("alpha", &server).await;
        let shared = client.lookup(&root, "shared").await.1.unwrap();
        let told: Vec<_> = (0..CLIENTS).map(|_| AtomicUsize::new(0)).collect();
        let (told, stop) = (Arc::new(told), Arc::new(AtomicBool::new(false)));
        let mut running = JoinSet::new();
        for number in 0..CLIENTS {
            let made = client.mkdir(&shared, &dir_name(number)).await;
            let seed = seed * CLIENTS as u64 + number as u64;
            let client = Client::new(server.address(), made.1.unwrap(), seed).await;
            let (told, stop) = (Arc::clone(&told), Arc::clone(&stop));
            running.spawn(async move { (number, client.work(&told[number], &stop).await) });
        }
        Self {
            server,
            running,
            told,
            stop,
            _sockets: sockets,
        }
    }

    pub fn told(&self) -> Told {
        self.told.iter().map(|told| told.load(SeqCst)).collect()
    }

    pub async fn stop(self) -> Histories {
        self.stop.store(true, SeqCst);
        let mut all = self.running.join_all().await;
        all.sort_by_key(|(number, _)| *number);
        self.server.shutdown().await;
        Histories(all.into_iter().map(|(_, history)| history).collect())
    }
}

struct Client {
    rpc: RpcClient,
    dir: Vec<u8>,
    dice: Dice,
    files: Files,
    /// What the directory was after each change.
    history: Vec<Digests>,
}

impl Client {
    async fn new(address: &NfsAddress, dir: Vec<u8>, seed: u64) -> Self {
        Self {
            rpc: RpcClient::connect(address).await,
            dir,
            dice: Dice::new(seed),
            files: Files::new(),
            history: vec![Digests::new()],
        }
    }

    async fn work(mut self, told: &AtomicUsize, stop: &AtomicBool) -> Vec<Digests> {
        while !stop.load(SeqCst) {
            if self.change().await {
                told.store(self.history.len() - 1, SeqCst);
            }
        }
        self.history
    }

    fn note(&mut self) {
        self.history.push(digests(&self.files));
    }

    fn name(&mut self) -> String {
        format!("file-{}", self.dice.below(NAMES))
    }

    /// Change something, and return whether the reply says that it is stable.
    async fn change(&mut self) -> bool {
        let name = self.name();
        let dir = self.dir.clone();
        let Some(file) = self.rpc.lookup(&dir, &name).await.1 else {
            let made = self.rpc.create_unchecked(&dir, &name).await;
            assert_eq!(made.0, 0);
            self.files.insert(name, Vec::new());
            self.note();
            return true;
        };
        match self.dice.below(10) {
            0 => {
                assert_eq!(self.rpc.remove(&dir, &name).await, 0);
                self.files.remove(&name);
            }
            1 | 2 => {
                let to = self.name();
                assert_eq!(self.rpc.rename(&dir, &name, &dir, &to).await.0, 0);
                let content = self.files.remove(&name).unwrap();
                self.files.insert(to, content);
            }
            3 => {
                let bytes = self.dice.below(FILE_BYTES_MAX);
                let size = Attrs {
                    size: Some(bytes as u64),
                    ..Attrs::default()
                };
                assert_eq!(self.rpc.setattr(&file, &size).await, 0);
                self.files.get_mut(&name).unwrap().resize(bytes, 0);
            }
            4 => {
                let mut w = XdrWriter::new();
                w.write_opaque(&file);
                w.write_u64(0);
                w.write_u32(0);
                let args = w.into_bytes();
                assert_eq!(self.rpc.status(nfs_proc::COMMIT, &args).await, 0);
                // It changes nothing, but everything before it is stable now.
                return true;
            }
            5 | 6 => return self.write(&name, &file, FILE_SYNC).await,
            _ => return self.write(&name, &file, UNSTABLE).await,
        }
        self.note();
        true
    }

    async fn write(&mut self, name: &str, file: &[u8], stable: u32) -> bool {
        let len = 1 + self.dice.below(WRITE_BYTES_MAX);
        let at = self.dice.below(FILE_BYTES_MAX - WRITE_BYTES_MAX);
        let version = self.history.len().to_le_bytes();
        let data: Vec<u8> = version.into_iter().cycle().take(len).collect();
        let mut w = XdrWriter::new();
        w.write_opaque(file);
        w.write_u64(at as u64);
        w.write_u32(u32::try_from(len).unwrap());
        w.write_u32(stable);
        w.write_opaque(&data);
        let args = w.into_bytes();
        let reply = self.rpc.call(NFS_PROGRAM, nfs_proc::WRITE, &args).await;
        assert_eq!(XdrReader::new(&reply).read_u32().unwrap(), 0);
        let content = self.files.get_mut(name).unwrap();
        content.resize(content.len().max(at + len), 0);
        content[at..at + len].copy_from_slice(&data);
        self.note();
        // The count, the stability and the verifier end the reply.
        let said = &reply[reply.len() - 12..reply.len() - 8];
        said != UNSTABLE.to_be_bytes()
    }
}

/// What the directory of each client was after each of its changes.
pub struct Histories(Vec<Vec<Digests>>);

impl Histories {
    /// Open the store, and find the directory of each client as one of its changes has left it.
    /// Returns why the store is wrong if it is.
    pub async fn check(&self, store: &Path, told: &Told) -> Result<(), String> {
        let vfs = open(store).map_err(|err| format!("the store does not open: {err}"))?;
        for (client, history) in self.0.iter().enumerate() {
            let path = format!("shared/{}", dir_name(client));
            let found = files_in(&vfs, &path).await?;
            let found = digests(&found);
            // The same state can occur twice. The latest one says nothing wrong.
            let Some(step) = history.iter().rposition(|state| *state == found) else {
                return Err(format!("client {client} has never had these files"));
            };
            if step < told[client] {
                let told = told[client];
                return Err(format!(
                    "client {client} is at {step}, and {told} was stable"
                ));
            }
        }
        Ok(())
    }
}

async fn files_in(vfs: &SpaceVfs, path: &str) -> Result<Files, String> {
    let said = |err: space_core::SpaceError| format!("{path}: {err}");
    let dir = vfs.lookup_rel_path(path).map_err(said)?;
    let dir = dir.ok_or_else(|| format!("{path} is missing"))?;
    let mut files = Files::new();
    for (name, ino) in vfs.store().get_dirents(dir).map_err(said)? {
        let read = vfs.read(ino, 0, u32::MAX).await;
        let read = read.map_err(|stat| format!("{path}/{name} cannot be read: {stat:?}"))?;
        files.insert(name, read.data);
    }
    Ok(files)
}
