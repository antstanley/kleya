//! Pure-Rust asynchronous single-port `MOUNTv3` + `NFSv3` TCP loopback server on `127.0.0.1`.

use crate::{
    proto::{
        decode_fh, encode_fh, encode_post_op_attr, encode_post_op_fh, mount_proc, nfs_proc,
        CreateHow3, NfsStat3, NfsTime3, SAttr3, FILE_SYNC, FSF3_CANSETTIME, FSF3_HOMOGENEOUS,
        FSF3_LINK, FSF3_SYMLINK, MOUNT_PROGRAM, MOUNT_V3, NFS_PROGRAM, NFS_V3, VERF3_LEN,
    },
    rpc::{
        build_accepted_reply, build_prog_mismatch_reply, parse_rpc_call, read_rpc_record,
        write_rpc_record, AcceptStat, RpcCall,
    },
    storage::ROOT_INO,
    vfs::SpaceVfs,
    xdr::{XdrReader, XdrWriter},
};
use space_core::{crypto::random_bytes, Result};
use std::{net::SocketAddr, sync::Arc};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};
use tracing::{debug, warn};

/// Running single-port `MOUNTv3` + `NFSv3` server handle bound to `127.0.0.1:<ephemeral>`.
pub struct NfsServerHandle {
    addr: SocketAddr,
    mount_id: u64,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl NfsServerHandle {
    /// Bound `127.0.0.1:<port>` address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Ephemeral TCP port serving both `MOUNTv3` and `NFSv3`.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Server's unique 64-bit mount identifier embedded in filehandles.
    #[must_use]
    pub const fn mount_id(&self) -> u64 {
        self.mount_id
    }

    /// Gracefully stop accepting new connections and await server task completion.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for NfsServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Builder and launcher for the loopback `MOUNTv3` + `NFSv3` server.
pub struct NfsServer;

impl NfsServer {
    /// Bind `127.0.0.1:0` and start serving `MOUNTv3` + `NFSv3` for `vfs`.
    pub async fn bind_loopback(vfs: Arc<SpaceVfs>) -> Result<NfsServerHandle> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let id_bytes: [u8; 8] = random_bytes()?;
        let mount_id = u64::from_be_bytes(id_bytes).max(1);
        let write_verf: [u8; VERF3_LEN] = random_bytes()?;

        let ctx = Arc::new(ServerCtx {
            vfs,
            mount_id,
            write_verf,
        });
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, peer)) => {
                                let _ = stream.set_nodelay(true);
                                debug!(%peer, "accepted loopback NFSv3 connection");
                                let conn_ctx = Arc::clone(&ctx);
                                tokio::spawn(async move {
                                    if let Err(err) = serve_connection(stream, conn_ctx).await {
                                        debug!(%peer, error = %err, "NFSv3 connection closed");
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(error = %err, "NFSv3 accept error");
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(NfsServerHandle {
            addr,
            mount_id,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }
}

struct ServerCtx {
    vfs: Arc<SpaceVfs>,
    mount_id: u64,
    write_verf: [u8; VERF3_LEN],
}

async fn serve_connection(mut stream: TcpStream, ctx: Arc<ServerCtx>) -> Result<()> {
    loop {
        let Some(record) = read_rpc_record(&mut stream).await? else {
            return Ok(());
        };
        let call = match parse_rpc_call(&record) {
            Ok(c) => c,
            Err(err) => {
                debug!(error = %err, "malformed ONC-RPC call");
                return Ok(());
            }
        };
        let reply = dispatch_rpc(&ctx, &call).await;
        write_rpc_record(&mut stream, &reply).await?;
    }
}

async fn dispatch_rpc(ctx: &ServerCtx, call: &RpcCall<'_>) -> Vec<u8> {
    match call.prog {
        MOUNT_PROGRAM => {
            if call.vers != MOUNT_V3 {
                return build_prog_mismatch_reply(call.xid, MOUNT_V3, MOUNT_V3);
            }
            handle_mount(ctx, call)
        }
        NFS_PROGRAM => {
            if call.vers != NFS_V3 {
                return build_prog_mismatch_reply(call.xid, NFS_V3, NFS_V3);
            }
            handle_nfs(ctx, call).await
        }
        _ => build_accepted_reply(call.xid, AcceptStat::ProgUnavail, &[]),
    }
}

fn handle_mount(ctx: &ServerCtx, call: &RpcCall<'_>) -> Vec<u8> {
    let mut r = XdrReader::new(call.args);
    let mut w = XdrWriter::with_capacity(64);
    match call.proc_num {
        mount_proc::NULL | mount_proc::UMNT | mount_proc::UMNTALL => {
            build_accepted_reply(call.xid, AcceptStat::Success, &[])
        }
        mount_proc::DUMP => {
            // Empty mount list (bool = false).
            w.write_bool(false);
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        mount_proc::MNT => {
            let Ok(dirpath) = r.read_string(1024) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let expected = format!("/{}", ctx.vfs.space_name());
            if dirpath != expected && dirpath != "/" {
                // MNT3ERR_NOENT = 2
                w.write_u32(NfsStat3::NoEnt as u32);
                return build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes());
            }
            // MNT3_OK = 0, fhandle3, auth_flavors = [AUTH_UNIX(1), AUTH_NONE(0)]
            w.write_u32(0);
            w.write_opaque(&encode_fh(ctx.mount_id, ROOT_INO));
            w.write_u32(2);
            w.write_u32(1);
            w.write_u32(0);
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        mount_proc::EXPORT => {
            // Single export entry: /<space> with empty group list.
            w.write_bool(true);
            w.write_string(&format!("/{}", ctx.vfs.space_name()));
            w.write_bool(false); // ex_groups = nil
            w.write_bool(false); // next export = nil
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        _ => build_accepted_reply(call.xid, AcceptStat::ProcUnavail, &[]),
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_nfs(ctx: &ServerCtx, call: &RpcCall<'_>) -> Vec<u8> {
    let mut r = XdrReader::new(call.args);
    let mut w = XdrWriter::with_capacity(256);

    match call.proc_num {
        nfs_proc::NULL => build_accepted_reply(call.xid, AcceptStat::Success, &[]),
        nfs_proc::GETATTR => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    attr.encode(&mut w);
                }
                Err(stat) => w.write_u32(stat as u32),
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::SETATTR => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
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
                Ok(ino) => match ctx.vfs.setattr(ino, sattr, guard).await {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w);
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
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => match ctx.vfs.lookup(dir_ino, &name) {
                    Ok((child_ino, child_attr, dir_attr)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        w.write_opaque(&encode_fh(ctx.mount_id, child_ino));
                        encode_post_op_attr(&mut w, Some(&child_attr));
                        encode_post_op_attr(&mut w, Some(&dir_attr));
                    }
                    Err((stat, dir_attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, dir_attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::ACCESS => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(req_bits) = r.read_u32() else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.access(ino, req_bits)) {
                Ok((allowed, attr)) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, Some(&attr));
                    w.write_u32(allowed);
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READLINK => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(ino) => match ctx.vfs.readlink(ino) {
                    Ok((target, attr)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, Some(&attr));
                        w.write_string(&target);
                    }
                    Err((stat, attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READ => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(offset), Ok(count)) = (r.read_u64(), r.read_u32()) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(ino) => match ctx.vfs.read(ino, offset, count.min(1_048_576)).await {
                    Ok(res) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, Some(&res.attr));
                        w.write_u32(u32::try_from(res.data.len()).unwrap_or(u32::MAX));
                        w.write_bool(res.eof);
                        w.write_opaque(&res.data);
                    }
                    Err((stat, attr)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, attr.as_ref());
                    }
                },
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::WRITE => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(offset), Ok(count), Ok(_stable), Ok(data)) = (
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
                        let attr = ctx.vfs.getattr(ino).ok();
                        match attr {
                            Some(a) => {
                                w.write_bool(true);
                                a.to_wcc_attr().encode(&mut w);
                                encode_post_op_attr(&mut w, Some(&a));
                            }
                            None => {
                                w.write_bool(false);
                                w.write_bool(false);
                            }
                        }
                        return build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes());
                    }
                    match ctx.vfs.write(ino, offset, &data).await {
                        Ok(res) => {
                            w.write_u32(NfsStat3::Ok as u32);
                            res.file_wcc.encode(&mut w);
                            w.write_u32(res.count);
                            w.write_u32(FILE_SYNC);
                            w.write_fixed_opaque(&ctx.write_verf);
                        }
                        Err((stat, wcc)) => {
                            w.write_u32(stat as u32);
                            wcc.encode(&mut w);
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
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(name), Ok(how)) = (r.read_string(255), CreateHow3::decode(&mut r)) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => {
                    match ctx
                        .vfs
                        .create(dir_ino, &name, how, call.cred.uid, call.cred.gid)
                        .await
                    {
                        Ok(created) => {
                            w.write_u32(NfsStat3::Ok as u32);
                            encode_post_op_fh(&mut w, ctx.mount_id, Some(created.ino));
                            encode_post_op_attr(&mut w, Some(&created.attr));
                            created.dir_wcc.encode(&mut w);
                        }
                        Err((stat, wcc)) => {
                            w.write_u32(stat as u32);
                            wcc.encode(&mut w);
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
        nfs_proc::MKDIR => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let (Ok(name), Ok(sattr)) = (r.read_string(255), SAttr3::decode(&mut r)) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => {
                    match ctx
                        .vfs
                        .mkdir(dir_ino, &name, sattr, call.cred.uid, call.cred.gid)
                    {
                        Ok(created) => {
                            w.write_u32(NfsStat3::Ok as u32);
                            encode_post_op_fh(&mut w, ctx.mount_id, Some(created.ino));
                            encode_post_op_attr(&mut w, Some(&created.attr));
                            created.dir_wcc.encode(&mut w);
                        }
                        Err((stat, wcc)) => {
                            w.write_u32(stat as u32);
                            wcc.encode(&mut w);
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
        nfs_proc::SYMLINK => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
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
                Ok(dir_ino) => match ctx.vfs.symlink(
                    dir_ino,
                    &name,
                    &target,
                    sattr,
                    call.cred.uid,
                    call.cred.gid,
                ) {
                    Ok(created) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_fh(&mut w, ctx.mount_id, Some(created.ino));
                        encode_post_op_attr(&mut w, Some(&created.attr));
                        created.dir_wcc.encode(&mut w);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w);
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
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => match ctx.vfs.remove(dir_ino, &name) {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w);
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
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            let Ok(name) = r.read_string(255) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res {
                Ok(dir_ino) => match ctx.vfs.rmdir(dir_ino, &name) {
                    Ok(wcc) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        wcc.encode(&mut w);
                    }
                    Err((stat, wcc)) => {
                        w.write_u32(stat as u32);
                        wcc.encode(&mut w);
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
                decode_fh(&mut r, ctx.mount_id),
                r.read_string(255),
                decode_fh(&mut r, ctx.mount_id),
                r.read_string(255),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match (from_fh, to_fh) {
                (Ok(f_ino), Ok(t_ino)) => {
                    match ctx.vfs.rename(f_ino, &from_name, t_ino, &to_name) {
                        Ok((from_wcc, to_wcc)) => {
                            w.write_u32(NfsStat3::Ok as u32);
                            from_wcc.encode(&mut w);
                            to_wcc.encode(&mut w);
                        }
                        Err((stat, from_wcc, to_wcc)) => {
                            w.write_u32(stat as u32);
                            from_wcc.encode(&mut w);
                            to_wcc.encode(&mut w);
                        }
                    }
                }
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
                decode_fh(&mut r, ctx.mount_id),
                decode_fh(&mut r, ctx.mount_id),
                r.read_string(255),
            ) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match (file_fh, dir_fh) {
                (Ok(f_ino), Ok(d_ino)) => match ctx.vfs.link(f_ino, d_ino, &name) {
                    Ok((file_attr, dir_wcc)) => {
                        w.write_u32(NfsStat3::Ok as u32);
                        encode_post_op_attr(&mut w, Some(&file_attr));
                        dir_wcc.encode(&mut w);
                    }
                    Err((stat, file_attr, dir_wcc)) => {
                        w.write_u32(stat as u32);
                        encode_post_op_attr(&mut w, file_attr.as_ref());
                        dir_wcc.encode(&mut w);
                    }
                },
                (Err(stat), _) | (_, Err(stat)) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                    w.write_bool(false);
                    w.write_bool(false);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::READDIR => handle_readdir(ctx, call.xid, &mut r, false),
        nfs_proc::READDIRPLUS => handle_readdir(ctx, call.xid, &mut r, true),
        nfs_proc::FSSTAT => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, Some(&attr));
                    let total_bytes: u64 = 1_099_511_627_776; // 1 TiB logical sparse space
                    w.write_u64(total_bytes);
                    w.write_u64(total_bytes / 2);
                    w.write_u64(total_bytes / 2);
                    w.write_u64(10_000_000);
                    w.write_u64(9_000_000);
                    w.write_u64(9_000_000);
                    w.write_u32(0); // invarsec
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::FSINFO => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, Some(&attr));
                    w.write_u32(1_048_576); // rtmax
                    w.write_u32(65_536); // rtpref
                    w.write_u32(4_096); // rtmult
                    w.write_u32(1_048_576); // wtmax
                    w.write_u32(65_536); // wtpref
                    w.write_u32(4_096); // wtmult
                    w.write_u32(65_536); // dtpref
                    w.write_u64(u64::MAX / 2); // maxfilesize
                    w.write_u32(0); // time_delta.seconds
                    w.write_u32(1); // time_delta.nseconds
                    w.write_u32(FSF3_LINK | FSF3_SYMLINK | FSF3_HOMOGENEOUS | FSF3_CANSETTIME);
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::PATHCONF => {
            let Ok(fh_res) = decode_fh(&mut r, ctx.mount_id) else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    encode_post_op_attr(&mut w, Some(&attr));
                    w.write_u32(32_000); // linkmax
                    w.write_u32(255); // name_max
                    w.write_bool(true); // no_trunc
                    w.write_bool(false); // chown_restricted
                    w.write_bool(false); // case_insensitive
                    w.write_bool(true); // case_preserving
                }
                Err(stat) => {
                    w.write_u32(stat as u32);
                    encode_post_op_attr(&mut w, None);
                }
            }
            build_accepted_reply(call.xid, AcceptStat::Success, &w.into_bytes())
        }
        nfs_proc::COMMIT => {
            let (Ok(fh_res), Ok(_offset), Ok(_count)) =
                (decode_fh(&mut r, ctx.mount_id), r.read_u64(), r.read_u32())
            else {
                return build_accepted_reply(call.xid, AcceptStat::GarbageArgs, &[]);
            };
            match fh_res.and_then(|ino| ctx.vfs.getattr(ino)) {
                Ok(attr) => {
                    w.write_u32(NfsStat3::Ok as u32);
                    w.write_bool(true);
                    attr.to_wcc_attr().encode(&mut w);
                    encode_post_op_attr(&mut w, Some(&attr));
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

fn handle_readdir(ctx: &ServerCtx, xid: u32, r: &mut XdrReader<'_>, plus: bool) -> Vec<u8> {
    let Ok(fh_res) = decode_fh(r, ctx.mount_id) else {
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
        Ok(dir_ino) => match ctx.vfs.readdir(dir_ino, cookie) {
            Ok(res) => {
                w.write_u32(NfsStat3::Ok as u32);
                encode_post_op_attr(&mut w, Some(&res.dir_attr));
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
                        encode_post_op_attr(&mut w, Some(&item.attr));
                        encode_post_op_fh(&mut w, ctx.mount_id, Some(item.ino));
                    }
                }
                w.write_bool(false); // end of entry list
                w.write_bool(eof);
            }
            Err((stat, attr)) => {
                w.write_u32(stat as u32);
                encode_post_op_attr(&mut w, attr.as_ref());
            }
        },
        Err(stat) => {
            w.write_u32(stat as u32);
            encode_post_op_attr(&mut w, None);
        }
    }
    build_accepted_reply(xid, AcceptStat::Success, &w.into_bytes())
}
