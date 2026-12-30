//! Pure-Rust asynchronous `MOUNTv3` + `NFSv3` server on one owner-only local endpoint.
//!
//! Four checks apply in this order: who owns the connecting socket, the single-use export token,
//! the stage of the server ([`Phase`]), and the uid in the request.

use crate::{
    access::{authorize, authorize_mount, settle_claim, Access, Phase},
    dispatch::{serve_connection, Connection, Patience},
    gate::hold_has_ended,
    limits::{
        EXPORT_PATH_BYTES_MAX, EXPORT_TOKEN_BYTES, NFS_ACCEPT_RETRY_DELAY_MS, NFS_CONNECTIONS_MAX,
    },
    listener::{listen, Incoming, NfsAddress, NfsEndpoint, Stream},
    names::{NameAt, NameCall},
    peer::may_connect,
    proto::{
        encode_post_op_attr, encode_post_op_fh, mount_proc, nfs_proc, CreateHow3, FileHandles,
        FileSystemId, NfsStat3, NfsTime3, SAttr3, FILE_SYNC, FSF3_CANSETTIME, FSF3_HOMOGENEOUS,
        FSF3_LINK, FSF3_SYMLINK, MOUNT_PROGRAM, MOUNT_V3, NFS_PROGRAM, NFS_V3, UNSTABLE, VERF3_LEN,
    },
    rpc::{
        build_accepted_reply, build_auth_error_reply, build_prog_mismatch_reply, nfs_status,
        AcceptStat, RpcCall, AUTH_SYS,
    },
    stability::{answered_stability, observe, Promise},
    storage::ROOT_INO,
    vfs::SpaceVfs,
    xdr::{XdrReader, XdrWriter},
};
use space_core::{crypto::random_bytes, limits::FILE_BYTES_MAX, Result, SpaceError};
use std::{
    fmt::Write as _,
    io,
    pin::pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{watch, RwLock},
    task::{JoinHandle, JoinSet},
};
use tracing::{debug, warn};

/// What a server that is being stopped gives up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stop {
    Nothing,
    /// Requests that wait for the store, a peer or an inode lock.
    ColdReads,
    /// The listener and every connection, once its requests in progress have ended.
    Connections,
}

/// Running `MOUNTv3` + `NFSv3` server for one mount.
pub struct NfsServerHandle {
    address: NfsAddress,
    token: String,
    ctx: Arc<ServerCtx>,
    task: Option<JoinHandle<()>>,
}

impl NfsServerHandle {
    /// Address that the mount command connects to.
    #[must_use]
    pub const fn address(&self) -> &NfsAddress {
        &self.address
    }

    /// Lowercase hex token that lets one `MNT` succeed, for the path `/<space>/<token>`.
    #[must_use]
    pub fn export_token(&self) -> &str {
        &self.token
    }

    /// Serve the owner from now on. Call this once the mount command has succeeded.
    ///
    /// Fails if the token has not been used, because then nothing has mounted this server.
    pub async fn activate(&self) -> Result<()> {
        let mut served = self.ctx.served.write().await;
        if !matches!(served.phase, Phase::Claimed | Phase::Mounting) {
            return Err(SpaceError::Io(io::Error::other(format!(
                "the NFS server cannot be activated while it is {:?}",
                served.phase
            ))));
        }
        served.phase = Phase::Active;
        assert!(served.vfs.is_some());
        Ok(())
    }

    /// Show no content from now on, but go on taking what the owner has written.
    pub fn refuse_reads(&self) {
        self.ctx.shows_nothing.store(true, Ordering::SeqCst);
    }

    /// Answer `NFS3ERR_STALE` to everything from now on, and let go of the stored data.
    ///
    /// Gives up requests that wait, and returns once every other request in progress has ended.
    pub async fn revoke(&self) {
        self.ctx.stop(Stop::ColdReads);
        let vfs = {
            let mut served = self.ctx.served.write().await;
            assert!(served.phase <= Phase::Revoked);
            served.phase = Phase::Revoked;
            served.vfs.take()
        };
        if let Some(vfs) = vfs {
            vfs.flights().abort_unneeded().await;
        }
    }

    /// Give up requests that wait, let the others in progress finish, and close the listener and
    /// every connection. Then abort the chunk flights that no flush waits for.
    pub async fn shutdown(mut self) {
        self.ctx.stop(Stop::Connections);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        assert!(self.task.is_none());
        let vfs = self.ctx.served.read().await.vfs.clone();
        if let Some(vfs) = vfs {
            vfs.flights().abort_unneeded().await;
        }
    }
}

impl Drop for NfsServerHandle {
    fn drop(&mut self) {
        self.ctx.stop(Stop::Connections);
        if let Some(task) = self.task.take() {
            // The connections belong to this task and end with it.
            task.abort();
            let served = self.ctx.served.try_read();
            if let Some(vfs) = served.ok().as_ref().and_then(|served| served.vfs.as_ref()) {
                drop(vfs.flights().abort_unneeded());
            }
        }
    }
}

/// Launcher for the `MOUNTv3` + `NFSv3` server.
pub struct NfsServer;

impl NfsServer {
    /// Listen at `endpoint` and wait for one mount of `vfs`.
    pub async fn bind(endpoint: NfsEndpoint, vfs: Arc<SpaceVfs>) -> Result<NfsServerHandle> {
        let (incoming, address) = listen(endpoint).await?;
        let token = new_export_token()?;
        let ctx = Arc::new(ServerCtx {
            handles: FileHandles::new()?,
            fsid: FileSystemId::random()?,
            write_verf: random_bytes()?,
            export_path: format!("/{}/{token}", vfs.space_name()),
            owner_uid: vfs.store().owner_uid(),
            served: RwLock::new(Served {
                phase: Phase::AwaitingMount,
                vfs: Some(vfs),
            }),
            stop: watch::channel(Stop::Nothing).0,
            shows_nothing: AtomicBool::new(false),
        });
        let task = tokio::spawn(accept_connections(incoming, Arc::clone(&ctx)));
        Ok(NfsServerHandle {
            address,
            token,
            ctx,
            task: Some(task),
        })
    }
}

fn new_export_token() -> Result<String> {
    let bytes: [u8; EXPORT_TOKEN_BYTES] = random_bytes()?;
    let mut token = String::with_capacity(2 * EXPORT_TOKEN_BYTES);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    assert_eq!(token.len(), 2 * EXPORT_TOKEN_BYTES);
    Ok(token)
}

/// What is served, and at which stage. Each request holds this lock for reading until it ends.
struct Served {
    phase: Phase,
    /// `None` once revoked.
    vfs: Option<Arc<SpaceVfs>>,
}

pub(crate) struct ServerCtx {
    served: RwLock<Served>,
    stop: watch::Sender<Stop>,
    /// Makes an active server an ending one, without waiting for the requests in progress.
    shows_nothing: AtomicBool,
    handles: FileHandles,
    fsid: FileSystemId,
    write_verf: [u8; VERF3_LEN],
    /// The only path that can be mounted, once.
    export_path: String,
    owner_uid: u32,
}

impl ServerCtx {
    fn stop(&self, stage: Stop) {
        self.stop.send_if_modified(|current| {
            let later = stage > *current;
            *current = stage.max(*current);
            later
        });
    }

    /// Wait until `stage` is given up.
    pub(crate) async fn stopped(&self, stage: Stop) {
        // The sender is part of `self`, so this ends only with the stage.
        let _ = self.stop.subscribe().wait_for(|at| *at >= stage).await;
    }
}

async fn accept_connections(mut incoming: Box<dyn Incoming>, ctx: Arc<ServerCtx>) {
    let mut connections = JoinSet::new();
    loop {
        let admitted = tokio::select! {
            biased;
            () = ctx.stopped(Stop::Connections) => break,
            admitted = admit(incoming.as_mut(), ctx.owner_uid) => admitted,
        };
        while connections.try_join_next().is_some() {}
        let Some(stream) = admitted else { continue };
        if connections.len() >= NFS_CONNECTIONS_MAX {
            warn!(max = NFS_CONNECTIONS_MAX, "closed a surplus NFS connection");
            continue;
        }
        let ctx = Arc::clone(&ctx);
        connections.spawn(async move {
            if let Err(err) = serve_connection(stream, &ctx).await {
                debug!(error = %err, "NFS connection closed");
            }
        });
        assert!(connections.len() <= NFS_CONNECTIONS_MAX);
    }
    drop(incoming);
    while connections.join_next().await.is_some() {}
}

/// Accept one connection, and return it if its socket belongs to root or the owner.
async fn admit(incoming: &mut dyn Incoming, owner_uid: u32) -> Option<Box<dyn Stream>> {
    let accepted = match incoming.accept().await {
        Ok(accepted) => accepted,
        Err(err) => {
            warn!(error = %err, "NFS accept error");
            tokio::time::sleep(Duration::from_millis(NFS_ACCEPT_RETRY_DELAY_MS)).await;
            return None;
        }
    };
    match accepted.peer.owner().await {
        Ok(_) if !accepted.stream.is_open() => {
            debug!("refused an NFS connection that was reset while its owner was looked up");
            None
        }
        Ok(uid) if may_connect(uid, owner_uid) => Some(accepted.stream),
        Ok(uid) => {
            debug!(uid, "refused an NFS connection of another user");
            None
        }
        Err(err) => {
            warn!(error = %err, "refused an NFS connection whose owner is unknown");
            None
        }
    }
}

/// Answer one call.
pub(crate) async fn dispatch_rpc(
    ctx: &ServerCtx,
    connection: &Connection,
    call: &RpcCall<'_>,
) -> Vec<u8> {
    match call.prog {
        MOUNT_PROGRAM => {
            if call.vers != MOUNT_V3 {
                return build_prog_mismatch_reply(call.xid, MOUNT_V3, MOUNT_V3);
            }
            handle_mount(ctx, call).await
        }
        NFS_PROGRAM => {
            if call.vers != NFS_V3 {
                return build_prog_mismatch_reply(call.xid, NFS_V3, NFS_V3);
            }
            handle_authorized_nfs(ctx, connection, call).await
        }
        _ => build_accepted_reply(call.xid, AcceptStat::ProgUnavail, &[]),
    }
}

async fn handle_mount(ctx: &ServerCtx, call: &RpcCall<'_>) -> Vec<u8> {
    let success = |body: &[u8]| build_accepted_reply(call.xid, AcceptStat::Success, body);
    if call.proc_num == mount_proc::NULL {
        return success(&[]);
    }
    if call.proc_num > mount_proc::EXPORT {
        return build_accepted_reply(call.xid, AcceptStat::ProcUnavail, &[]);
    }
    let uid = match authorize_mount(call.cred) {
        Ok(uid) => uid,
        Err(stat) => return build_auth_error_reply(call.xid, stat),
    };
    let mut w = XdrWriter::with_capacity(64);
    match call.proc_num {
        mount_proc::MNT => {
            let path = XdrReader::new(call.args).read_opaque(EXPORT_PATH_BYTES_MAX);
            if ctx.claim_export(uid, path.ok().as_deref()).await {
                w.write_u32(NfsStat3::Ok as u32);
                w.write_opaque(&ctx.handles.encode(ROOT_INO));
                w.write_u32(1); // One flavor is accepted.
                w.write_u32(AUTH_SYS);
            } else {
                w.write_u32(NfsStat3::Acces as u32); // Same number as MNT3ERR_ACCES.
            }
        }
        // Empty lists: which Space is mounted concerns nobody else.
        mount_proc::DUMP | mount_proc::EXPORT => w.write_bool(false),
        _ => assert!(matches!(
            call.proc_num,
            mount_proc::UMNT | mount_proc::UMNTALL
        )),
    }
    success(&w.into_bytes())
}

impl ServerCtx {
    /// Use up the export token if `path` is the one path that can be mounted.
    async fn claim_export(&self, uid: u32, path: Option<&[u8]>) -> bool {
        // Later attempts must not wait for the exclusive lock, which would hold up requests.
        if self.served.read().await.phase != Phase::AwaitingMount {
            return false;
        }
        let expected = self.export_path.as_bytes();
        let known = path.is_some_and(|path| self.handles.same_bytes(path, expected));
        if !known || !may_connect(uid, self.owner_uid) {
            return false;
        }
        let mut served = self.served.write().await;
        if served.phase != Phase::AwaitingMount {
            return false;
        }
        served.phase = Phase::Claimed;
        true
    }

    /// Find out from an `NFSv3` call for whom the export token was used.
    async fn settle_claim(&self, call: &RpcCall<'_>) {
        // Only a server that waits for this takes the exclusive lock.
        if self.served.read().await.phase != Phase::Claimed {
            return;
        }
        let target = (call.proc_num, names_root(self, call.args));
        let mut served = self.served.write().await;
        let next = settle_claim(served.phase, target, call.cred, self.owner_uid);
        if served.phase == Phase::Claimed && next == Phase::AwaitingMount {
            warn!(cred = ?call.cred, "refused a mount of another user");
        }
        served.phase = next;
    }
}

/// Answer an `NFSv3` call if the stage of the server and the credential allow it.
async fn handle_authorized_nfs(
    ctx: &ServerCtx,
    connection: &Connection,
    call: &RpcCall<'_>,
) -> Vec<u8> {
    if call.proc_num > nfs_proc::COMMIT {
        return build_accepted_reply(call.xid, AcceptStat::ProcUnavail, &[]);
    }
    ctx.settle_claim(call).await;
    let served = ctx.served.read().await;
    let phase = match served.phase {
        Phase::Active if ctx.shows_nothing.load(Ordering::SeqCst) => Phase::Ending,
        phase => phase,
    };
    let on_root = phase < Phase::Active && names_root(ctx, call.args);
    let target = (call.proc_num, on_root);
    let access = authorize(phase, target, call.cred, ctx.owner_uid);
    let refused = |stat| {
        let body = failure_body(call.proc_num, stat);
        build_accepted_reply(call.xid, AcceptStat::Success, &body)
    };
    match access {
        Access::Denied(stat) => return build_auth_error_reply(call.xid, stat),
        Access::Refused(stat) => return refused(stat),
        Access::Full | Access::NoPermissions => {}
    }
    if call.proc_num == nfs_proc::NULL {
        return build_accepted_reply(call.xid, AcceptStat::Success, &[]);
    }
    let Some(vfs) = &served.vfs else {
        return refused(NfsStat3::Stale);
    };
    let promise = Promise::of(call);
    if promise != Promise::None {
        // Not in `run`, because this wait needs no place: it ends with a sync that is under way.
        vfs.store().until_free().await;
    }
    let patience = patience_of(ctx, vfs, call);
    let procedure = answer_nfs(ctx, vfs, call, access, &patience);
    let answered = pin!(connection.run(ctx, procedure, &patience));
    let (reply, touched) = observe(answered).await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(stat) => return refused(stat),
    };
    // This is no wait that `run` may give up, because the change has been made.
    let kept = promise.after(touched).keep(vfs.store()).await;
    let is_kept = kept.is_ok() || !matches!(call.proc_num, nfs_proc::WRITE | nfs_proc::COMMIT);
    // The file is gone, for example because another host has the workspace now.
    let is_gone =
        call.proc_num == nfs_proc::COMMIT && nfs_status(&reply) == Some(NfsStat3::Stale as u32);
    if !is_kept || is_gone {
        // The file has the data, or the store takes no change any more, which is said elsewhere.
        vfs.refused_files().note_harmless();
    }
    kept.map_or_else(refused, |()| reply)
}

/// Run a procedure, and run it again once a workspace that held it up no longer does, if replies
/// are to wait on this system. A procedure that ends with `NFS3ERR_JUKEBOX` has changed nothing.
async fn answer_nfs(
    ctx: &ServerCtx,
    vfs: &SpaceVfs,
    call: &RpcCall<'_>,
    access: Access,
    patience: &Patience<'_>,
) -> Vec<u8> {
    let mut holds = vfs.holds_to_wait_for();
    loop {
        if let Some(holds) = &mut holds {
            holds.mark_unchanged();
        }
        let reply = handle_nfs(ctx, vfs, call, access).await;
        let Some(holds) = &mut holds else {
            return reply;
        };
        let is_put_off = nfs_status(&reply) == Some(NfsStat3::Jukebox as u32);
        if !is_put_off {
            return reply;
        }
        patience.wait_long();
        if !hold_has_ended(holds).await {
            return reply;
        }
    }
}

/// A write waits for the lock of its file, unless it says that it waits for something else.
fn patience_of<'a>(ctx: &ServerCtx, vfs: &'a SpaceVfs, call: &RpcCall<'_>) -> Patience<'a> {
    let file = match call.proc_num {
        nfs_proc::WRITE => ctx.handles.decode(&mut XdrReader::new(call.args)),
        _ => return Patience::for_any_wait(),
    };
    match file {
        Ok(Ok(ino)) => Patience::for_lock(vfs.inode_locks(), ino),
        _ => Patience::for_any_wait(),
    }
}

/// Whether the first argument of a call is the handle of the mount's root directory.
fn names_root(ctx: &ServerCtx, args: &[u8]) -> bool {
    let handle = ctx.handles.decode(&mut XdrReader::new(args));
    matches!(handle, Ok(Ok(ROOT_INO)))
}

/// Result of a procedure that did nothing: the status, and no attributes.
fn failure_body(proc_num: u32, stat: NfsStat3) -> Vec<u8> {
    let absent_attributes = match proc_num {
        nfs_proc::GETATTR => 0,
        nfs_proc::SETATTR
        | nfs_proc::WRITE
        | nfs_proc::CREATE
        | nfs_proc::MKDIR
        | nfs_proc::SYMLINK
        | nfs_proc::MKNOD
        | nfs_proc::REMOVE
        | nfs_proc::RMDIR
        | nfs_proc::COMMIT => 2,
        nfs_proc::LINK => 3,
        nfs_proc::RENAME => 4,
        _ => 1,
    };
    assert_ne!(stat, NfsStat3::Ok);
    let mut w = XdrWriter::with_capacity(20);
    w.write_u32(stat as u32);
    for _ in 0..absent_attributes {
        w.write_bool(false);
    }
    w.into_bytes()
}

#[allow(clippy::too_many_lines)]
async fn handle_nfs(
    ctx: &ServerCtx,
    vfs: &SpaceVfs,
    call: &RpcCall<'_>,
    access: Access,
) -> Vec<u8> {
    let mut r = XdrReader::new(call.args);
    let mut w = XdrWriter::with_capacity(256);

    match call.proc_num {
        nfs_proc::NULL => build_accepted_reply(call.xid, AcceptStat::Success, &[]),
        nfs_proc::GETATTR => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    attr.encode(&mut w, ctx.fsid);
                }
                Err(stat) => w.write_u32(stat as u32),
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::SETATTR => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(sattr) = SAttr3::decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(has_guard) = r.read_bool() else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let guard = if has_guard {
                let Ok(t) = NfsTime3::decode(&mut r) else {
                    return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
                };
                Some(t)
            } else {
                None
            };
            match fh_res {
                Ok(ino) => match vfs.setattr(ino, sattr, guard).await {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::LOOKUP => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => match vfs.lookup(dir_ino, &name) {
                    Ok((child_ino, child_attr, dir_attr)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        w.write_opaque(&ctx.handles.encode(child_ino));
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&child_attr));
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&dir_attr));
                    }
                    Err((stat, dir_attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, dir_attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::ACCESS => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(req_bits) = r.read_u32() else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let req_bits = match access {
                Access::Full => req_bits,
                _ => 0,
            };
            match fh_res.and_then(|ino| vfs.access(ino, req_bits)) {
                Ok((allowed, attr)) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                    w.write_u32(allowed);
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READLINK => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(ino) => match vfs.readlink(ino) {
                    Ok((target, attr)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                        w.write_string(&target);
                    }
                    Err((stat, attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READ => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(offset), Ok(count)) = (r.read_u64(), r.read_u32()) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(ino) => match vfs.read(ino, offset, count.min(1_048_576)).await {
                    Ok(res) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&res.attr));
                        w.write_u32(u32::try_from(res.data.len()).unwrap_or(u32::MAX));
                        w.write_bool(res.eof);
                        w.write_opaque(&res.data);
                    }
                    Err((stat, attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::WRITE => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(offset), Ok(count), Ok(stable @ UNSTABLE..=FILE_SYNC), Ok(data)) = (
                r.read_u64(),
                r.read_u32(),
                r.read_u32(),
                r.read_opaque(1_048_576),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(ino) => {
                    if (count as usize) != data.len() {
                        w.write_u32(NfsStat3::Inval as u32);
                        let attr = vfs.getattr(ino).ok();
                        if let Some(a) = attr {
                            w.write_bool(true);
                            a.to_wcc_attr().encode(&mut w);
                            encode_post_op_attr(&mut w, ctx.fsid, Some(&a));
                        } else {
                            w.write_bool(false);
                            w.write_bool(false);
                        }
                        return build_accepted_reply(
                            call.xid,
                            AcceptStat::Success,
                            &w.into_bytes(),
                        );
                    }
                    match vfs.write(ino, offset, &data).await {
                        Ok(res) => {
                            w.write_u32(NfsStat3::Ok as u32);
                            res.file_wcc.encode(&mut w, ctx.fsid);
                            w.write_u32(res.count);
                            w.write_u32(answered_stability(stable));
                            w.write_fixed_opaque(&ctx.write_verf);
                        }
                        Err((stat, wcc)) => {
                            w.write_u32(stat as u32);
                            wcc.encode(&mut w, ctx.fsid);
                        }
                    }
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::CREATE => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(name), Ok(how)) = (r.read_string(255), CreateHow3::decode(&mut r)) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir) => match vfs
                    .create_name(NameCall::Create {
                        at: NameAt { dir, name },
                        how,
                    })
                    .await
                {
                    Ok(created) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_fh(&mut w, &ctx.handles, created.ino);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&created.attr));
                        created.dir_wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::MKDIR => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(name), Ok(sattr)) = (r.read_string(255), SAttr3::decode(&mut r)) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir) => match vfs
                    .create_name(NameCall::MakeDir {
                        at: NameAt { dir, name },
                        sattr,
                    })
                    .await
                {
                    Ok(created) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_fh(&mut w, &ctx.handles, created.ino);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&created.attr));
                        created.dir_wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::SYMLINK => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(name), Ok(sattr), Ok(target)) = (
                r.read_string(255),
                SAttr3::decode(&mut r),
                r.read_string(4096),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir) => match vfs
                    .create_name(NameCall::Symlink {
                        at: NameAt { dir, name },
                        target,
                        sattr,
                    })
                    .await
                {
                    Ok(created) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_fh(&mut w, &ctx.handles, created.ino);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&created.attr));
                        created.dir_wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::MKNOD => {
            w.write_u32(NfsStat3::NotSupp as u32);
            w.write_bool(false);
            w.write_bool(false);
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::REMOVE => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir) => match vfs
                    .remove_name(NameCall::Remove(NameAt { dir, name }))
                    .await
                {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::RMDIR => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir) => match vfs
                    .remove_name(NameCall::RemoveDir(NameAt { dir, name }))
                    .await
                {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w, ctx.fsid);
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::RENAME => {
            let (Ok(from_fh), Ok(from_name), Ok(to_fh), Ok(to_name)) = (
                ctx.handles.decode(&mut r),
                r.read_string(255),
                ctx.handles.decode(&mut r),
                r.read_string(255),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match (from_fh, to_fh) {
                (Ok(from), Ok(to)) => match vfs
                    .rename_name(
                        NameAt {
                            dir: from,
                            name: from_name,
                        },
                        NameAt {
                            dir: to,
                            name: to_name,
                        },
                    )
                    .await
                {
                    Ok((from_wcc, to_wcc)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        from_wcc.encode(&mut w, ctx.fsid);
                        to_wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, from_wcc, to_wcc)) => {
                        w.write_u32(stat as u32);
                        from_wcc.encode(&mut w, ctx.fsid);
                        to_wcc.encode(&mut w, ctx.fsid);
                    }
                },
                (Err(stat), _) | (_, Err(stat)) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::LINK => {
            let (Ok(file_fh), Ok(dir_fh), Ok(name)) = (
                ctx.handles.decode(&mut r),
                ctx.handles.decode(&mut r),
                r.read_string(255),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match (file_fh, dir_fh) {
                (Ok(file), Ok(dir)) => match vfs.link_name(file, NameAt { dir, name }).await {
                    Ok((file_attr, dir_wcc)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&file_attr));
                        dir_wcc.encode(&mut w, ctx.fsid);
                    }
                    Err((stat, file_attr, dir_wcc)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, ctx.fsid, file_attr.as_ref());
                        dir_wcc.encode(&mut w, ctx.fsid);
                    }
                },
                (Err(stat), _) | (_, Err(stat)) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READDIR => handle_readdir(ctx, vfs, call.xid, &mut r, false),
        nfs_proc::READDIRPLUS => handle_readdir(ctx, vfs, call.xid, &mut r, true),
        nfs_proc::FSSTAT => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let found = fh_res.and_then(|ino| {
                let attr = vfs.getattr(ino)?;
                let space = vfs.store().volume_space().map_err(|_| NfsStat3::Io)?;
                Ok((attr, space))
            });
            match found {
                Ok((attr, space)) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                    w.write_u64(space.total_bytes);
                    w.write_u64(space.free_bytes);
                    w.write_u64(space.available_bytes);
                    w.write_u64(space.total_files);
                    w.write_u64(space.free_files);
                    w.write_u64(space.available_files);
                    w.write_u32(0); // invarsec
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::FSINFO => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                    w.write_u32(1_048_576); // rtmax
                    w.write_u32(65_536); // rtpref
                    w.write_u32(4_096); // rtmult
                    w.write_u32(1_048_576); // wtmax
                    w.write_u32(65_536); // wtpref
                    w.write_u32(4_096); // wtmult
                    w.write_u32(65_536); // dtpref
                    w.write_u64(FILE_BYTES_MAX); // maxfilesize
                    w.write_u32(0); // time_delta.seconds
                    w.write_u32(1); // time_delta.nseconds
                    w.write_u32(FSF3_LINK | FSF3_SYMLINK | FSF3_HOMOGENEOUS | FSF3_CANSETTIME);
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::PATHCONF => {
            let Ok(fh_res) = ctx.handles.decode(&mut r) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                    w.write_u32(32_000); // linkmax
                    w.write_u32(255); // name_max
                    w.write_bool(true); // no_trunc
                    w.write_bool(true); // chown_restricted
                    w.write_bool(false); // case_insensitive
                    w.write_bool(true); // case_preserving
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, ctx.fsid, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::COMMIT => {
            let (Ok(fh_res), Ok(_offset), Ok(_count)) =
                (ctx.handles.decode(&mut r), r.read_u64(), r.read_u32())
            else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| vfs.commit(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    w.write_bool(true);
                    attr.to_wcc_attr().encode(&mut w);
                    encode_post_op_attr(&mut w, ctx.fsid, Some(&attr));
                    w.write_fixed_opaque(&ctx.write_verf);
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        _ => build_accepted_reply(call.xid, AcceptStat::ProcUnavail, &[]),
    }
}

fn handle_readdir(
    ctx: &ServerCtx,
    vfs: &SpaceVfs,
    xid: u32,
    r: &mut XdrReader<'_>,
    plus: bool,
) -> Vec<u8> {
    let Ok(fh_res) = ctx.handles.decode(r) else {
        return build_accepted_reply(xid, AcceptStat::GarbageArgs, &[]);
    };
    let (Ok(cookie), Ok(_verf), Ok(_dircount)) =
        (r.read_u64(), r.read_fixed_opaque(VERF3_LEN), r.read_u32())
    else {
        return build_accepted_reply(xid, AcceptStat::GarbageArgs, &[]);
    };
    let maxcount = if plus {
        let Ok(mc) = r.read_u32() else {
            return build_accepted_reply(xid, AcceptStat::GarbageArgs, &[]);
        };
        mc as usize
    } else {
        65_536usize
    };
    let budget = maxcount.clamp(1024, 524_288);

    let mut w = XdrWriter::with_capacity(512);
    match fh_res {
        Ok(dir_ino) => match vfs.readdir(dir_ino, cookie) {
            Ok(res) => {
                w.write_u32(NfsStat3::Ok as u32);
                encode_post_op_attr(&mut w, ctx.fsid, Some(&res.dir_attr));
                w.write_fixed_opaque(&[0u8; VERF3_LEN]);

                let mut eof = res.eof;
                for item in res.entries {
                    let estimated_entry = if plus {
                        item.name.len() + 160
                    } else {
                        item.name.len() + 32
                    };
                    if w.len() + estimated_entry + 16 > budget {
                        eof = false;
                        break;
                    }
                    w.write_bool(true);
                    w.write_u64(item.ino);
                    w.write_string(&item.name);
                    w.write_u64(item.cookie);
                    if plus {
                        encode_post_op_attr(&mut w, ctx.fsid, Some(&item.attr));
                        encode_post_op_fh(&mut w, &ctx.handles, item.ino);
                    }
                }
                w.write_bool(false); // end of entry list
                w.write_bool(eof);
            }
            Err((stat, attr)) => {
                w.write_u32(stat as u32);
                encode_post_op_attr(&mut w, ctx.fsid, attr.as_ref());
            }
        },
        Err(stat) => {
            w.write_u32(stat as u32);
            encode_post_op_attr(&mut w, ctx.fsid, None);
        }
    }
    build_accepted_reply(xid, AcceptStat::Success, &w.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        limits::NFS_INFLIGHT_RPCS_MAX,
        listener::{Accepted, PeerSocket},
        rpc::{read_rpc_record, write_rpc_record, Credential},
        storage::{disk::power::SlowDisk, Room},
        ColdReadPolicy, EncryptedLocalStore, OfflineChunkHydrator,
    };
    use async_trait::async_trait;
    use space_core::model::SpaceName;
    use std::{
        collections::VecDeque,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{duplex, AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream, ReadBuf};

    mod power_loss;

    impl Stream for DuplexStream {}

    /// Client end of a connection that was reset after its owner had been found.
    struct Reset(DuplexStream);

    impl AsyncRead for Reset {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Reset {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, bytes)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    impl Stream for Reset {
        fn is_open(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn a_connection_that_was_reset_is_not_judged_by_a_later_one() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let (mut client, stream) = duplex(4_096);
        let accepted = Accepted {
            stream: Box::new(Reset(stream)),
            peer: PeerSocket::Unix(Ok(0)),
        };
        let script = Scripted(VecDeque::from([Ok(accepted)]));
        let task = tokio::spawn(accept_connections(Box::new(script), Arc::clone(&ctx)));
        assert!(!null_call_is_answered(&mut client).await);
        ctx.stop(Stop::Connections);
        task.await.unwrap();
    }

    /// Listener whose results are given in advance. It then waits for ever.
    struct Scripted(VecDeque<io::Result<Accepted>>);

    #[async_trait]
    impl Incoming for Scripted {
        async fn accept(&mut self) -> io::Result<Accepted> {
            match self.0.pop_front() {
                Some(result) => result,
                None => std::future::pending().await,
            }
        }
    }

    fn connection(uid: io::Result<u32>) -> (DuplexStream, io::Result<Accepted>) {
        let (client, stream) = duplex(4_096);
        let accepted = Accepted {
            stream: Box::new(stream),
            peer: PeerSocket::Unix(uid),
        };
        (client, Ok(accepted))
    }

    fn context(dir: &std::path::Path) -> Arc<ServerCtx> {
        let store = EncryptedLocalStore::open(dir, [1; 32], 1_024).unwrap();
        let name = SpaceName::new("docs").unwrap();
        let hydrator = Arc::new(OfflineChunkHydrator);
        let vfs = SpaceVfs::new(name, Arc::new(store), hydrator, ColdReadPolicy::default());
        Arc::new(ServerCtx {
            served: RwLock::new(Served {
                phase: Phase::AwaitingMount,
                vfs: Some(Arc::new(vfs.unwrap())),
            }),
            stop: watch::channel(Stop::Nothing).0,
            shows_nothing: AtomicBool::new(false),
            handles: FileHandles::new().unwrap(),
            fsid: FileSystemId::random().unwrap(),
            write_verf: [0; VERF3_LEN],
            export_path: "/docs/token".into(),
            owner_uid: 1_000,
        })
    }

    async fn null_call_is_answered(client: &mut DuplexStream) -> bool {
        let mut w = XdrWriter::new();
        for word in [7, 0, 2, NFS_PROGRAM, NFS_V3, nfs_proc::NULL, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        if write_rpc_record(client, &w.into_bytes()).await.is_err() {
            return false;
        }
        matches!(read_rpc_record(client).await, Ok(Some(_)))
    }

    #[tokio::test(start_paused = true)]
    async fn an_accept_error_is_followed_by_the_next_connection() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let (mut client, accepted) = connection(Ok(1_000));
        let failure = || Err(io::Error::other("too many open files"));
        let script = Scripted(VecDeque::from([failure(), failure(), accepted]));
        let started = tokio::time::Instant::now();
        let task = tokio::spawn(accept_connections(Box::new(script), Arc::clone(&ctx)));
        assert!(null_call_is_answered(&mut client).await);
        let pause = Duration::from_millis(NFS_ACCEPT_RETRY_DELAY_MS);
        assert_eq!(started.elapsed().as_millis(), 2 * pause.as_millis());
        ctx.stop(Stop::Connections);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn only_sockets_of_root_and_the_owner_are_read_from() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let owners = [
            Ok(0),
            Ok(1_000),
            Ok(1_001),
            Err(io::Error::other("unknown")),
        ];
        let (mut clients, script): (Vec<_>, VecDeque<_>) =
            owners.into_iter().map(connection).unzip();
        let task = tokio::spawn(accept_connections(
            Box::new(Scripted(script)),
            Arc::clone(&ctx),
        ));
        for (client, served) in clients.iter_mut().zip([true, true, false, false]) {
            assert_eq!(null_call_is_answered(client).await, served);
        }
        ctx.stop(Stop::Connections);
        task.await.unwrap();
        for client in &mut clients {
            assert_eq!(client.read_to_end(&mut Vec::new()).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_cannot_hold_up_the_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let (client, stream) = duplex(8);
        let accepted = Accepted {
            stream: Box::new(stream),
            peer: PeerSocket::Unix(Ok(0)),
        };
        let script = Scripted(VecDeque::from([Ok(accepted)]));
        let task = tokio::spawn(accept_connections(Box::new(script), Arc::clone(&ctx)));
        let (_unread, mut writer) = tokio::io::split(client);
        let mut w = XdrWriter::new();
        for word in [7, 0, 2, NFS_PROGRAM, NFS_V3, nfs_proc::NULL, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        write_rpc_record(&mut writer, &w.into_bytes())
            .await
            .unwrap();
        ctx.stop(Stop::Connections);
        let limit = Duration::from_secs(20);
        tokio::time::timeout(limit, task).await.unwrap().unwrap();
    }

    /// It is not taken for one that waits, for which there may be no place.
    #[tokio::test]
    async fn a_procedure_with_much_to_do_is_answered_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let connection = Connection::without_places();
        let long = async {
            for _ in 0..10_000 {
                tokio::task::consume_budget().await;
            }
            vec![1]
        };
        let patience = Patience::for_any_wait();
        assert_eq!(connection.run(&ctx, long, &patience).await, Ok(vec![1]));
        let waits = std::future::pending();
        let run = connection.run(&ctx, waits, &patience).await;
        assert_eq!(run, Err(NfsStat3::Jukebox));
    }

    /// A change that has to wait for a sync under way needs neither a place nor the thread.
    #[tokio::test]
    async fn a_change_waits_for_the_disk_without_a_place() {
        let dir = tempfile::tempdir().unwrap();
        // The database has another name until the store is complete.
        drop(context(dir.path()));
        let ctx = context(dir.path());
        ctx.served.write().await.phase = Phase::Active;
        let vfs = Arc::clone(ctx.served.read().await.vfs.as_ref().unwrap());
        let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
        let mut w = XdrWriter::new();
        w.write_opaque(&ctx.handles.encode(shared));
        w.write_string("new");
        // No attributes.
        (0..6).for_each(|_| w.write_u32(0));
        let args = w.into_bytes();

        let store = Arc::clone(vfs.store());
        store.sync().unwrap();
        let disk = Arc::new(SlowDisk::new(&dir.path().join("meta.redb")));
        store.begin(Room::Free).unwrap().commit_unsynced().unwrap();
        let syncing = tokio::spawn(async move { store.synced().await });
        let waited = Arc::clone(&disk);
        let begun = tokio::task::spawn_blocking(move || waited.wait_for_sync());
        begun.await.unwrap();
        // Whoever keeps the thread until then has done so for too long.
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            drop(disk);
        });
        let changing = Arc::clone(&ctx);
        let change = tokio::spawn(async move {
            let call = RpcCall {
                xid: 1,
                prog: NFS_PROGRAM,
                vers: NFS_V3,
                proc_num: nfs_proc::MKDIR,
                cred: Credential::Sys { uid: 1_000 },
                args: &args,
            };
            let connection = Connection::without_places();
            nfs_status(&handle_authorized_nfs(&changing, &connection, &call).await)
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!late.is_finished(), "the change has kept the thread");
        assert!(!change.is_finished());
        assert_eq!(change.await.unwrap(), Some(NfsStat3::Ok as u32));
        syncing.await.unwrap().unwrap();
        late.join().unwrap();
    }

    /// Without a place, a write waits for the writes before it, and for nothing else.
    #[tokio::test]
    async fn a_call_needs_a_place_once_its_wait_can_take_long() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let connection = Connection::without_places();
        let locks = crate::InodeLocks::default();
        let write = || async {
            drop(locks.exclusive(20).await);
            vec![1]
        };
        let patience = Patience::for_lock(&locks, 20);
        let held = locks.exclusive(20).await;
        let release = async move {
            tokio::task::yield_now().await;
            drop(held);
        };
        let (reply, ()) = tokio::join!(connection.run(&ctx, write(), &patience), release);
        assert_eq!(reply, Ok(vec![1]));

        let held = locks.exclusive(20).await;
        let fetch = async {
            tokio::task::yield_now().await;
            held.wait_long()
        };
        let (reply, wait) = tokio::join!(connection.run(&ctx, write(), &patience), fetch);
        assert_eq!(reply, Err(NfsStat3::Jukebox));
        drop(wait);
        let is_held = async {
            patience.wait_long();
            std::future::pending().await
        };
        let reply = connection.run(&ctx, is_held, &patience).await;
        assert_eq!(reply, Err(NfsStat3::Jukebox));
    }

    #[tokio::test(start_paused = true)]
    async fn no_more_calls_are_read_than_may_be_unanswered() {
        const NULL_CALL: [u32; 10] = [7, 0, 2, NFS_PROGRAM, NFS_V3, nfs_proc::NULL, 0, 0, 0, 0];
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        // Too small for a reply, so that the first one keeps the others waiting.
        let (client, stream) = duplex(8);
        let serving = tokio::spawn(async move { serve_connection(Box::new(stream), &ctx).await });
        let (mut reader, mut writer) = tokio::io::split(client);
        let call: Vec<u8> = NULL_CALL.iter().flat_map(|w| w.to_be_bytes()).collect();
        for _ in 0..NFS_INFLIGHT_RPCS_MAX {
            let taken = write_rpc_record(&mut writer, &call);
            tokio::time::timeout(Duration::from_secs(1), taken)
                .await
                .expect("a call below the limit is not read")
                .unwrap();
        }
        {
            let mut surplus = pin!(write_rpc_record(&mut writer, &call));
            let waited = tokio::time::timeout(Duration::from_secs(60), &mut surplus).await;
            assert!(waited.is_err(), "a call above the limit was read");
            assert!(read_rpc_record(&mut reader).await.unwrap().is_some());
            surplus.await.unwrap();
        }
        for _ in 0..NFS_INFLIGHT_RPCS_MAX {
            assert!(read_rpc_record(&mut reader).await.unwrap().is_some());
        }
        drop((reader, writer));
        serving.await.unwrap().unwrap();
    }

    #[test]
    fn a_failure_has_one_absent_attribute_for_each_object_of_its_procedure() {
        for (proc_num, words) in [(1, 0), (2, 2), (3, 1), (7, 2), (14, 4), (15, 3), (21, 2)] {
            let body = failure_body(proc_num, NfsStat3::Acces);
            assert_eq!(body.len(), 4 + 4 * words, "{proc_num}");
            assert!(body[4..].iter().all(|byte| *byte == 0));
        }
    }
}
