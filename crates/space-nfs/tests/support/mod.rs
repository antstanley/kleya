//! `MOUNTv3` + `NFSv3` client and fakes shared by the protocol tests.
#![allow(dead_code, clippy::missing_panics_doc)]

use async_trait::async_trait;
use space_core::{crypto::random_bytes, model::Blake3Digest, model::SpaceName, Result};
use space_nfs::{
    proto::{mount_proc, nfs_proc, MOUNT_PROGRAM, NFS_PROGRAM, VERF3_LEN},
    rpc::{read_rpc_record, write_rpc_record, MSG_CALL, RPC_VERSION_2},
    xdr::{XdrReader, XdrWriter},
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, LeaseGate, NfsAddress,
    NfsEndpoint, NfsServerHandle, OfflineChunkHydrator, SharedClaims, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, RwLock,
    },
};
use tokio::io::{AsyncRead, AsyncWrite};

pub mod calls;
pub mod claims;
pub mod gate;
pub mod kernel;
pub mod scripted;
pub mod volume;

/// Uid of this process.
pub fn owner_uid() -> u32 {
    tempfile::tempdir()
        .unwrap()
        .path()
        .metadata()
        .unwrap()
        .uid()
}

/// Temporary directory that only its owner can enter.
pub fn private_dir() -> tempfile::TempDir {
    let private = std::fs::Permissions::from_mode(0o700);
    let dir = tempfile::Builder::new().permissions(private).tempdir();
    dir.unwrap()
}

/// Every kind of endpoint that this system can listen on. A socket is put into `dir`.
pub fn endpoints(dir: &Path) -> Vec<NfsEndpoint> {
    vec![
        NfsEndpoint::UnixSocket(dir.join("nfs.sock")),
        #[cfg(target_os = "linux")]
        NfsEndpoint::LoopbackTcp,
    ]
}

/// An empty Space with its local store in `dir`.
pub fn space(dir: &Path, name: &str, hydrator: Arc<dyn ChunkHydrator>) -> Arc<SpaceVfs> {
    space_with_policy(dir, name, hydrator, ColdReadPolicy::default())
}

/// An empty Space whose workspaces take changes as `gate` says.
pub fn gated_space(
    dir: &Path,
    name: &str,
    policy: ColdReadPolicy,
    gate: Arc<dyn LeaseGate>,
) -> Arc<SpaceVfs> {
    let vfs = space_with_policy(dir, name, Arc::new(OfflineChunkHydrator), policy);
    let vfs = Arc::into_inner(vfs).unwrap();
    Arc::new(vfs.with_lease_gate(gate))
}

/// An empty Space whose claims are those of `claims`.
pub fn space_with_claims(
    dir: &Path,
    name: &str,
    hydrator: Arc<dyn ChunkHydrator>,
    claims: Arc<dyn SharedClaims>,
) -> Arc<SpaceVfs> {
    let vfs = Arc::into_inner(space(dir, name, hydrator)).unwrap();
    Arc::new(vfs.with_claims(claims))
}

/// An empty Space whose reads of cold files are answered by `policy` on every system.
pub fn space_with_policy(
    dir: &Path,
    name: &str,
    hydrator: Arc<dyn ChunkHydrator>,
    policy: ColdReadPolicy,
) -> Arc<SpaceVfs> {
    let store = EncryptedLocalStore::open(dir, random_bytes().unwrap(), 1024 * 1024).unwrap();
    let name = SpaceName::new(name).unwrap();
    Arc::new(SpaceVfs::new(name, Arc::new(store), hydrator, policy).unwrap())
}

/// Byte stream of either kind of endpoint.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// Credential that a client sends.
#[derive(Clone)]
pub enum Cred {
    /// Well-formed `AUTH_SYS`.
    Sys(u32),
    /// Any flavor with any body.
    Raw(u32, Vec<u8>),
}

impl Cred {
    fn encode(&self) -> (u32, Vec<u8>) {
        match self {
            Self::Sys(uid) => {
                let mut w = XdrWriter::new();
                w.write_u32(0);
                w.write_string("test-host");
                w.write_u32(*uid);
                w.write_u32(*uid);
                w.write_u32(0);
                (1, w.into_bytes())
            }
            Self::Raw(flavor, body) => (*flavor, body.clone()),
        }
    }
}

/// ONC-RPC client. Except with `send` and `receive`, it has one request outstanding at a time.
pub struct RpcClient {
    pub stream: Box<dyn Stream>,
    pub cred: Cred,
    xid: AtomicU32,
}

impl RpcClient {
    /// Connect as the owner.
    pub async fn connect(address: &NfsAddress) -> Self {
        let stream: Box<dyn Stream> = match address {
            #[cfg(target_os = "linux")]
            NfsAddress::Tcp(address) => {
                let stream = tokio::net::TcpStream::connect(address).await.unwrap();
                stream.set_nodelay(true).unwrap();
                Box::new(stream)
            }
            NfsAddress::Unix(path) => {
                Box::new(tokio::net::UnixStream::connect(path).await.unwrap())
            }
        };
        Self {
            stream,
            cred: Cred::Sys(owner_uid()),
            xid: AtomicU32::new(1),
        }
    }

    /// Send a call without waiting for its reply, and return its xid, or `None` if the
    /// connection is closed.
    pub async fn send(&mut self, prog: u32, proc_num: u32, args: &[u8]) -> Option<u32> {
        let xid = self.xid.fetch_add(1, Ordering::SeqCst);
        let (flavor, body) = self.cred.encode();
        let mut w = XdrWriter::with_capacity(40 + args.len());
        w.write_u32(xid);
        w.write_u32(MSG_CALL);
        w.write_u32(RPC_VERSION_2);
        w.write_u32(prog);
        w.write_u32(3);
        w.write_u32(proc_num);
        w.write_u32(flavor);
        w.write_opaque(&body);
        w.write_u32(0);
        w.write_u32(0);
        let mut pkt = w.into_bytes();
        pkt.extend_from_slice(args);
        write_rpc_record(&mut self.stream, &pkt).await.ok()?;
        Some(xid)
    }

    /// Next reply, whichever call it answers: its xid and what follows it.
    pub async fn receive(&mut self) -> Option<(u32, Vec<u8>)> {
        let reply = read_rpc_record(&mut self.stream).await.ok()??;
        let xid = XdrReader::new(&reply).read_u32().unwrap();
        Some((xid, reply[4..].to_vec()))
    }

    /// Send a call and return the reply after its xid, or `None` if the connection is closed.
    pub async fn exchange(&mut self, prog: u32, proc_num: u32, args: &[u8]) -> Option<Vec<u8>> {
        let sent = self.send(prog, proc_num, args).await?;
        let (xid, reply) = self.receive().await?;
        assert_eq!(xid, sent);
        Some(reply)
    }

    /// Send a call that is accepted, and return its result.
    pub async fn call(&mut self, prog: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
        let reply = self.exchange(prog, proc_num, args).await.unwrap();
        accepted(&reply)
    }

    /// Send a call whose credential is refused, and return the reason.
    pub async fn call_denied(&mut self, prog: u32, proc_num: u32, args: &[u8]) -> u32 {
        let reply = self.exchange(prog, proc_num, args).await.unwrap();
        let mut r = XdrReader::new(&reply);
        assert_eq!(r.read_u32().unwrap(), 1); // REPLY
        assert_eq!(r.read_u32().unwrap(), 1); // MSG_DENIED
        assert_eq!(r.read_u32().unwrap(), 1); // AUTH_ERROR
        let reason = r.read_u32().unwrap();
        assert_eq!(r.remaining(), 0);
        reason
    }

    /// Ask for `path`, and return the status and the root handle.
    pub async fn mnt(&mut self, path: &str) -> (u32, Option<Vec<u8>>) {
        let mut w = XdrWriter::new();
        w.write_string(path);
        let body = self
            .call(MOUNT_PROGRAM, mount_proc::MNT, &w.into_bytes())
            .await;
        let mut r = XdrReader::new(&body);
        match r.read_u32().unwrap() {
            0 => {
                let handle = r.read_opaque(64).unwrap();
                assert_eq!(r.read_u32().unwrap(), 1);
                assert_eq!(r.read_u32().unwrap(), 1); // AUTH_SYS and no other flavor.
                (0, Some(handle))
            }
            stat => (stat, None),
        }
    }

    /// Mount as the kernel does, and activate the server.
    pub async fn mount(&mut self, space: &str, server: &NfsServerHandle) -> Vec<u8> {
        let path = format!("/{space}/{}", server.export_token());
        let (stat, root) = self.mnt(&path).await;
        assert_eq!(stat, 0);
        server.activate().await.unwrap();
        root.unwrap()
    }

    /// Call an `NFSv3` procedure and return its status.
    pub async fn status(&mut self, proc_num: u32, args: &[u8]) -> u32 {
        let body = self.call(NFS_PROGRAM, proc_num, args).await;
        XdrReader::new(&body).read_u32().unwrap()
    }

    /// `SETATTR3` without a guard.
    pub async fn setattr(&mut self, fh: &[u8], attrs: &Attrs) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        attrs.encode(&mut w);
        w.write_bool(false);
        self.status(nfs_proc::SETATTR, &w.into_bytes()).await
    }

    /// `CREATE3` in mode `UNCHECKED` with attributes.
    pub async fn create_with(
        &mut self,
        dir_fh: &[u8],
        name: &str,
        attrs: &Attrs,
    ) -> (u32, Option<Vec<u8>>) {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        w.write_u32(0);
        attrs.encode(&mut w);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::CREATE, &w.into_bytes())
            .await;
        let (stat, fh, _) = parse_create_reply(&body);
        (stat, fh)
    }

    /// `GETATTR3` of an object that exists.
    pub async fn getattr(&mut self, fh: &[u8]) -> Fattr {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::GETATTR, &w.into_bytes())
            .await;
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32().unwrap(), 0);
        read_fattr3(&mut r)
    }

    pub async fn lookup(&mut self, dir_fh: &[u8], name: &str) -> (u32, Option<Vec<u8>>) {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::LOOKUP, &w.into_bytes())
            .await;
        let mut r = XdrReader::new(&body);
        let stat = r.read_u32().unwrap();
        if stat == 0 {
            let fh = r.read_opaque(64).unwrap();
            (0, Some(fh))
        } else {
            (stat, None)
        }
    }

    pub async fn create_exclusive(
        &mut self,
        dir_fh: &[u8],
        name: &str,
        verf: [u8; VERF3_LEN],
    ) -> (u32, Option<Vec<u8>>, Option<WccTimes>) {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        w.write_u32(2); // EXCLUSIVE
        w.write_fixed_opaque(&verf);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::CREATE, &w.into_bytes())
            .await;
        parse_create_reply(&body)
    }

    pub async fn create_unchecked(&mut self, dir_fh: &[u8], name: &str) -> (u32, Option<Vec<u8>>) {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        w.write_u32(0); // UNCHECKED
                        // empty sattr3 (6 false/0 fields)
        for _ in 0..6 {
            w.write_u32(0);
        }
        let body = self
            .call(NFS_PROGRAM, nfs_proc::CREATE, &w.into_bytes())
            .await;
        let (stat, fh, _) = parse_create_reply(&body);
        (stat, fh)
    }

    pub async fn write_file(
        &mut self,
        fh: &[u8],
        offset: u64,
        data: &[u8],
    ) -> (u32, Option<WccTimes>) {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        w.write_u64(offset);
        w.write_u32(u32::try_from(data.len()).unwrap());
        w.write_u32(2); // FILE_SYNC
        w.write_opaque(data);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::WRITE, &w.into_bytes())
            .await;
        let mut r = XdrReader::new(&body);
        let stat = r.read_u32().unwrap();
        let wcc = parse_wcc(&mut r);
        (stat, wcc)
    }

    pub async fn read_file(&mut self, fh: &[u8], offset: u64, count: u32) -> (u32, Vec<u8>) {
        let args = read_args(fh, offset, count);
        parse_read_reply(&self.call(NFS_PROGRAM, nfs_proc::READ, &args).await)
    }

    pub async fn rename(
        &mut self,
        from_dir: &[u8],
        from_name: &str,
        to_dir: &[u8],
        to_name: &str,
    ) -> (u32, Option<WccTimes>, Option<WccTimes>) {
        let mut w = XdrWriter::new();
        w.write_opaque(from_dir);
        w.write_string(from_name);
        w.write_opaque(to_dir);
        w.write_string(to_name);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::RENAME, &w.into_bytes())
            .await;
        let mut r = XdrReader::new(&body);
        let stat = r.read_u32().unwrap();
        let from_wcc = parse_wcc(&mut r);
        let to_wcc = parse_wcc(&mut r);
        (stat, from_wcc, to_wcc)
    }

    pub async fn mkdir(&mut self, dir_fh: &[u8], name: &str) -> (u32, Option<Vec<u8>>) {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        for _ in 0..6 {
            w.write_u32(0);
        }
        let body = self
            .call(NFS_PROGRAM, nfs_proc::MKDIR, &w.into_bytes())
            .await;
        let (stat, fh, _) = parse_create_reply(&body);
        (stat, fh)
    }

    pub async fn remove(&mut self, dir_fh: &[u8], name: &str) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::REMOVE, &w.into_bytes())
            .await;
        XdrReader::new(&body).read_u32().unwrap()
    }

    pub async fn rmdir(&mut self, dir_fh: &[u8], name: &str) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(dir_fh);
        w.write_string(name);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::RMDIR, &w.into_bytes())
            .await;
        XdrReader::new(&body).read_u32().unwrap()
    }

    pub async fn link(&mut self, file_fh: &[u8], dir_fh: &[u8], name: &str) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(file_fh);
        w.write_opaque(dir_fh);
        w.write_string(name);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::LINK, &w.into_bytes())
            .await;
        XdrReader::new(&body).read_u32().unwrap()
    }

    pub async fn fsstat(&mut self, fh: &[u8]) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(fh);
        let body = self
            .call(NFS_PROGRAM, nfs_proc::FSSTAT, &w.into_bytes())
            .await;
        XdrReader::new(&body).read_u32().unwrap()
    }
}

/// Result in the reply of a call that was accepted, given what follows the xid.
pub fn accepted(reply: &[u8]) -> Vec<u8> {
    let mut r = XdrReader::new(reply);
    assert_eq!(r.read_u32().unwrap(), 1); // REPLY
    assert_eq!(r.read_u32().unwrap(), 0); // MSG_ACCEPTED
    let _vf = r.read_u32().unwrap();
    let _vb = r.read_opaque(400).unwrap();
    assert_eq!(r.read_u32().unwrap(), 0); // SUCCESS
    let consumed = reply.len() - r.remaining();
    reply[consumed..].to_vec()
}

/// Arguments of `READ3`.
pub fn read_args(fh: &[u8], offset: u64, count: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(fh);
    w.write_u64(offset);
    w.write_u32(count);
    w.into_bytes()
}

/// Status and data in the result of `READ3`.
pub fn parse_read_reply(body: &[u8]) -> (u32, Vec<u8>) {
    let mut r = XdrReader::new(body);
    let stat = r.read_u32().unwrap();
    skip_post_op_attr(&mut r);
    if stat != 0 {
        return (stat, Vec::new());
    }
    let _count = r.read_u32().unwrap();
    let _eof = r.read_bool().unwrap();
    (0, r.read_opaque(1_048_576).unwrap())
}

#[derive(Debug, Clone, Copy)]
pub struct WccTimes {
    pub pre_ctime: (u32, u32),
    pub post_ctime: (u32, u32),
}

/// Attributes that the tests look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fattr {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub fsid: u64,
    pub ctime: (u32, u32),
}

/// `sattr3` whose absent fields are left alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct Attrs {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
}

impl Attrs {
    pub fn encode(&self, w: &mut XdrWriter) {
        for word in [self.mode, self.uid, self.gid] {
            w.write_bool(word.is_some());
            if let Some(word) = word {
                w.write_u32(word);
            }
        }
        w.write_bool(self.size.is_some());
        if let Some(size) = self.size {
            w.write_u64(size);
        }
        w.write_u32(0);
        w.write_u32(0);
    }
}

fn read_fattr3(r: &mut XdrReader<'_>) -> Fattr {
    let _ftype = r.read_u32().unwrap();
    let mode = r.read_u32().unwrap();
    let _nlink = r.read_u32().unwrap();
    let uid = r.read_u32().unwrap();
    let gid = r.read_u32().unwrap();
    let size = r.read_u64().unwrap();
    // Space used and device numbers.
    let _ = r.read_fixed_opaque(8 + 8).unwrap();
    let fsid = r.read_u64().unwrap();
    // File id, access and modification times.
    let _ = r.read_fixed_opaque(8 + 16).unwrap();
    let ctime = (r.read_u32().unwrap(), r.read_u32().unwrap());
    Fattr {
        mode,
        uid,
        gid,
        size,
        fsid,
        ctime,
    }
}

fn skip_post_op_attr(r: &mut XdrReader<'_>) -> Option<(u32, u32)> {
    if r.read_bool().unwrap() {
        Some(read_fattr3(r).ctime)
    } else {
        None
    }
}

fn parse_wcc(r: &mut XdrReader<'_>) -> Option<WccTimes> {
    let pre = if r.read_bool().unwrap() {
        let _sz = r.read_u64().unwrap();
        let _mt = (r.read_u32().unwrap(), r.read_u32().unwrap());
        Some((r.read_u32().unwrap(), r.read_u32().unwrap()))
    } else {
        None
    };
    let post = skip_post_op_attr(r);
    match (pre, post) {
        (Some(pre_ctime), Some(post_ctime)) => Some(WccTimes {
            pre_ctime,
            post_ctime,
        }),
        _ => None,
    }
}

fn parse_create_reply(body: &[u8]) -> (u32, Option<Vec<u8>>, Option<WccTimes>) {
    let mut r = XdrReader::new(body);
    let stat = r.read_u32().unwrap();
    if stat == 0 {
        let fh = if r.read_bool().unwrap() {
            Some(r.read_opaque(64).unwrap())
        } else {
            None
        };
        let _ = skip_post_op_attr(&mut r);
        let wcc = parse_wcc(&mut r);
        (0, fh, wcc)
    } else {
        let wcc = parse_wcc(&mut r);
        (stat, None, wcc)
    }
}

/// Hydrator with fixed chunks that records what is fetched.
pub struct MapHydrator {
    chunks: RwLock<BTreeMap<Blake3Digest, Vec<u8>>>,
    pub fetched: RwLock<Vec<Blake3Digest>>,
}

impl MapHydrator {
    pub fn new(chunks: BTreeMap<Blake3Digest, Vec<u8>>) -> Self {
        Self {
            chunks: RwLock::new(chunks),
            fetched: RwLock::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ChunkHydrator for MapHydrator {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.fetched.write().unwrap().push(*digest);
        Ok(self.chunks.read().unwrap().get(digest).cloned())
    }
}
