//! A mounted Space whose replies come when a script says so.
//!
//! The scripted server stands between the kernel's client and a real server. It can hold a reply,
//! put replies in another order, or answer `NFS3ERR_JUKEBOX` itself.
#![allow(clippy::panic)]

use super::{
    kernel::{can_mount, MountGuard},
    private_dir, space, RpcClient,
};
use space_core::model::WorkspaceName;
use space_nfs::{
    mount_space,
    proto::{nfs_proc, CreateHow3, NfsStat3, SAttr3, NFS_PROGRAM},
    rpc::{build_accepted_reply, parse_rpc_call, read_rpc_record, write_rpc_record, AcceptStat},
    xdr::{XdrReader, XdrWriter},
    MountRequest, NfsAddress, NfsEndpoint, NfsServer, NfsServerHandle, OfflineChunkHydrator,
    SpaceVfs,
};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::{
    io::split,
    net::UnixListener,
    sync::{mpsc, watch},
};

/// The endpoint that this system's client can mount. A socket is put into `dir`.
pub fn mount_endpoint(dir: &Path) -> NfsEndpoint {
    #[cfg(target_os = "linux")]
    let endpoint = {
        let _ = dir;
        NfsEndpoint::LoopbackTcp
    };
    #[cfg(not(target_os = "linux"))]
    let endpoint = NfsEndpoint::UnixSocket(dir.join("nfs.sock"));
    endpoint
}

/// What the script decides about a call.
pub enum Action {
    /// Pass it on, and send the reply after this time.
    After(Duration),
    /// Pass it on, and keep the reply until the value is `true`.
    Hold(watch::Receiver<bool>),
    /// Answer `NFS3ERR_JUKEBOX` without passing it on.
    Jukebox,
}

/// A call of the kernel's client, as far as scripts look at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    pub proc_num: u32,
    /// Inode of the first handle in its arguments.
    pub ino: u64,
}

type Script = Arc<dyn Fn(&Call) -> Action + Send + Sync>;

/// What has passed the scripted server.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub connections: usize,
    /// Most calls that were unanswered at the same time on one connection.
    pub outstanding_max: usize,
    /// Replies sent while an earlier call on the connection was unanswered.
    pub reordered: usize,
}

struct Stage {
    server: NfsAddress,
    script: RwLock<Script>,
    counts: Mutex<Counts>,
}

/// One connection of the kernel's client.
#[derive(Default)]
struct Line {
    /// Numbers of the calls that have no reply yet, in the order in which they came.
    unanswered: BTreeSet<u64>,
    /// By transaction, the calls that the real server has.
    passed_on: HashMap<u32, (u64, Action)>,
}

fn read_nfs_call(record: &[u8]) -> Option<(u32, Call)> {
    let call = parse_rpc_call(record).ok()?;
    if call.prog != NFS_PROGRAM || call.proc_num == nfs_proc::NULL {
        return None;
    }
    let mut args = XdrReader::new(call.args);
    let handle = args.read_opaque(64).ok()?;
    let ino = u64::from_be_bytes(*handle.first_chunk()?);
    let seen = Call {
        proc_num: call.proc_num,
        ino,
    };
    Some((call.xid, seen))
}

fn jukebox_reply(xid: u32, proc_num: u32) -> Vec<u8> {
    let absent_attributes = match proc_num {
        nfs_proc::READ => 1,
        nfs_proc::WRITE | nfs_proc::CREATE => 2,
        other => panic!("procedure {other} is not put off by a script"),
    };
    let mut w = XdrWriter::new();
    w.write_u32(NfsStat3::Jukebox as u32);
    for _ in 0..absent_attributes {
        w.write_bool(false);
    }
    build_accepted_reply(xid, AcceptStat::Success, &w.into_bytes())
}

impl Stage {
    fn listen(self: &Arc<Self>, dir: &Path) -> NfsAddress {
        let stage = Arc::clone(self);
        match &self.server {
            #[cfg(target_os = "linux")]
            NfsAddress::Tcp(_) => {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
                    panic!("not an IPv4 address");
                };
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::spawn(async move {
                    while let Ok((client, _)) = listener.accept().await {
                        client.set_nodelay(true).unwrap();
                        tokio::spawn(Arc::clone(&stage).carry(client));
                    }
                });
                NfsAddress::Tcp(address)
            }
            NfsAddress::Unix(_) => {
                let path = dir.join("script.sock");
                let listener = UnixListener::bind(&path).unwrap();
                tokio::spawn(async move {
                    while let Ok((client, _)) = listener.accept().await {
                        tokio::spawn(Arc::clone(&stage).carry(client));
                    }
                });
                NfsAddress::Unix(path)
            }
        }
    }

    async fn carry(self: Arc<Self>, client: impl super::Stream) {
        self.counts.lock().unwrap().connections += 1;
        let server = RpcClient::connect(&self.server).await.stream;
        let (mut from_client, mut to_client) = split(client);
        let (mut from_server, mut to_server) = split(server);
        let line = Mutex::new(Line::default());
        let (replies, mut ready) = mpsc::unbounded_channel::<(Option<u64>, Vec<u8>)>();
        let up = async {
            let mut number = 0;
            while let Ok(Some(record)) = read_rpc_record(&mut from_client).await {
                if let Some((xid, call)) = read_nfs_call(&record) {
                    number += 1;
                    if let Some(reply) = self.receive(&line, number, xid, &call) {
                        let _ = replies.send((Some(number), reply));
                        continue;
                    }
                }
                if write_rpc_record(&mut to_server, &record).await.is_err() {
                    return;
                }
            }
        };
        let down = async {
            while let Ok(Some(record)) = read_rpc_record(&mut from_server).await {
                let xid = u32::from_be_bytes(*record.first_chunk().unwrap());
                let passed_on = line.lock().unwrap().passed_on.remove(&xid);
                let replies = replies.clone();
                tokio::spawn(async move {
                    let number = passed_on.as_ref().map(|(number, _)| *number);
                    match passed_on {
                        Some((_, Action::Hold(mut end))) => {
                            let _ = end.wait_for(|over| *over).await;
                        }
                        Some((_, Action::After(delay))) if !delay.is_zero() => {
                            tokio::time::sleep(delay).await;
                        }
                        _ => {}
                    }
                    let _ = replies.send((number, record));
                });
            }
        };
        let answer = async {
            while let Some((number, record)) = ready.recv().await {
                if let Some(number) = number {
                    let mut line = line.lock().unwrap();
                    line.unanswered.remove(&number);
                    let overtook = line.unanswered.first().is_some_and(|first| *first < number);
                    self.counts.lock().unwrap().reordered += usize::from(overtook);
                }
                if write_rpc_record(&mut to_client, &record).await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            () = up => {}
            () = down => {}
            () = answer => {}
        }
    }

    /// Note a call, and answer it here if the script says so.
    fn receive(&self, line: &Mutex<Line>, number: u64, xid: u32, call: &Call) -> Option<Vec<u8>> {
        let script = Arc::clone(&self.script.read().unwrap());
        let action = script(call);
        let mut line = line.lock().unwrap();
        line.unanswered.insert(number);
        let mut counts = self.counts.lock().unwrap();
        counts.outstanding_max = counts.outstanding_max.max(line.unanswered.len());
        if matches!(action, Action::Jukebox) {
            return Some(jukebox_reply(xid, call.proc_num));
        }
        line.passed_on.insert(xid, (number, action));
        None
    }
}

/// A Space that is mounted through the scripted server.
pub struct Scripted {
    pub vfs: Arc<SpaceVfs>,
    pub server: NfsServerHandle,
    /// `ws/dev` on the mount.
    pub workspace: PathBuf,
    pub mountpoint: PathBuf,
    stage: Arc<Stage>,
    // Unmounts before the directories below it are removed.
    _guard: MountGuard,
    _dirs: [tempfile::TempDir; 3],
}

impl Scripted {
    /// Mount as the daemon does. Until there is a script, every reply is sent at once.
    pub async fn mounted() -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let (state_dir, socket_dir) = (private_dir(), private_dir());
        let mount_dir = tempfile::Builder::new()
            .prefix("kleya-nfs-")
            .permissions(fs::Permissions::from_mode(0o755))
            .tempdir_in("/tmp")
            .unwrap();
        let mountpoint = mount_dir.path().join("mnt");
        let hydrator = Arc::new(OfflineChunkHydrator);
        let vfs = space(state_dir.path(), "kleya-script", hydrator);
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let endpoint = mount_endpoint(socket_dir.path());
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let stage = Arc::new(Stage {
            server: server.address().clone(),
            script: RwLock::new(Arc::new(|_| Action::After(Duration::ZERO))),
            counts: Mutex::default(),
        });
        let address = stage.listen(socket_dir.path());
        let guard = MountGuard::new(&mountpoint);
        let request = MountRequest {
            space: vfs.space_name(),
            token: server.export_token(),
            mountpoint: &mountpoint,
        };
        mount_space(&address, request).await.unwrap();
        server.activate().await.unwrap();
        Some(Self {
            workspace: mountpoint.join("ws/dev"),
            vfs,
            server,
            mountpoint,
            stage,
            _guard: guard,
            _dirs: [mount_dir, state_dir, socket_dir],
        })
    }

    /// Decide about every later call with `script`.
    pub fn play(&self, script: impl Fn(&Call) -> Action + Send + Sync + 'static) {
        *self.stage.script.write().unwrap() = Arc::new(script);
    }

    pub fn counts(&self) -> Counts {
        *self.stage.counts.lock().unwrap()
    }

    /// Put a file with `content` into `ws/dev`, without the kernel, and return its inode.
    pub async fn put(&self, name: &str, content: &[u8]) -> u64 {
        const PART: usize = 1024 * 1024;
        let dir = self.vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
        let how = CreateHow3::Unchecked(SAttr3::default());
        let ino = self.vfs.create(dir, name, how).await.unwrap().ino;
        for (index, part) in content.chunks(PART).enumerate() {
            let offset = (index * PART) as u64;
            self.vfs.write(ino, offset, part).await.unwrap();
        }
        ino
    }

    /// Make a directory in `ws/dev`, without the kernel, and return its inode.
    pub fn put_dir(&self, name: &str) -> u64 {
        let dir = self.vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
        self.vfs.mkdir(dir, name, SAttr3::default()).unwrap().ino
    }

    pub async fn finish(self) {
        self.play(|_| Action::After(Duration::ZERO));
        super::kernel::unmount(&self.mountpoint).await;
        self.server.shutdown().await;
    }
}

/// The value at rank `percent` of `times`, which are sorted here.
pub fn percentile(times: &mut [Duration], percent: usize) -> Duration {
    assert!(!times.is_empty() && percent <= 100);
    times.sort_unstable();
    times[(times.len() * percent).div_ceil(100).max(1) - 1]
}

/// Longest time for operations that a script puts off or holds.
const OPERATIONS_LIMIT: Duration = Duration::from_secs(150);

/// Run `step` for each number below `count`, each in a thread of its own.
pub async fn in_threads<T: Send + 'static>(
    count: usize,
    step: impl Fn(usize) -> T + Send + Sync + 'static,
) -> Vec<T> {
    let step = Arc::new(step);
    let threads = (0..count).map(|index| {
        let step = Arc::clone(&step);
        std::thread::spawn(move || step(index))
    });
    let threads: Vec<_> = threads.collect();
    let ended = move || threads.into_iter().map(|t| t.join().unwrap()).collect();
    let ended = tokio::time::timeout(OPERATIONS_LIMIT, tokio::task::spawn_blocking(ended)).await;
    ended.expect("the operations do not end").unwrap()
}
