//! ONC-RPC v2 (RFC 5531) TCP record-marking and call/reply framing.

use crate::xdr::{XdrReader, XdrWriter};
use space_core::{Result, SpaceError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Hard maximum ONC-RPC record size (4 MiB).
pub const RPC_RECORD_MAX: usize = 4 * 1024 * 1024;
const LAST_FRAGMENT_BIT: u32 = 0x8000_0000;
const FRAGMENT_LEN_MASK: u32 = 0x7fff_ffff;

/// ONC-RPC message type: CALL (`0`).
pub const MSG_CALL: u32 = 0;
/// ONC-RPC message type: REPLY (`1`).
pub const MSG_REPLY: u32 = 1;
/// ONC-RPC version (`2`).
pub const RPC_VERSION_2: u32 = 2;

/// Reply status: message accepted (`0`).
pub const REPLY_MSG_ACCEPTED: u32 = 0;

/// Accepted reply status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AcceptStat {
    /// RPC executed successfully.
    Success = 0,
    /// Remote hasn't exported program.
    ProgUnavail = 1,
    /// Remote can't support version number.
    ProgMismatch = 2,
    /// Program can't support procedure.
    ProcUnavail = 3,
    /// Procedure can't decode params.
    GarbageArgs = 4,
    /// Internal server error.
    SystemErr = 5,
}

/// Extracted `AUTH_UNIX` caller identity (falls back to `0/0` for `AUTH_NONE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallerCred {
    /// Effective caller UID.
    pub uid: u32,
    /// Effective caller GID.
    pub gid: u32,
}

/// Parsed ONC-RPC v2 call header plus remaining procedure argument bytes.
#[derive(Debug, Clone)]
pub struct RpcCall<'a> {
    /// Transaction identifier echoed back in the reply.
    pub xid: u32,
    /// RPC program number (`100003` = NFS, `100005` = MOUNT).
    pub prog: u32,
    /// RPC program version (`3`).
    pub vers: u32,
    /// Procedure number within the program.
    pub proc_num: u32,
    /// Parsed caller UID/GID.
    pub cred: CallerCred,
    /// Remaining XDR-encoded procedure arguments.
    pub args: &'a [u8],
}

/// Read one complete ONC-RPC TCP record-marked message (`Ok(None)` on clean EOF).
pub async fn read_rpc_record<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut message = Vec::new();
    loop {
        let mut hdr = [0u8; 4];
        match reader.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && message.is_empty() => {
                return Ok(None);
            }
            Err(e) => return Err(SpaceError::Io(e)),
        }
        let word = u32::from_be_bytes(hdr);
        let is_last = (word & LAST_FRAGMENT_BIT) != 0;
        let frag_len = (word & FRAGMENT_LEN_MASK) as usize;
        let next_total = message.len().saturating_add(frag_len);
        if next_total > RPC_RECORD_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "ONC-RPC record",
                bytes: next_total,
                max: RPC_RECORD_MAX,
            });
        }
        let start = message.len();
        message.resize(next_total, 0);
        reader.read_exact(&mut message[start..next_total]).await?;
        if is_last {
            return Ok(Some(message));
        }
    }
}

/// Write a single final ONC-RPC TCP record-marked reply frame.
pub async fn write_rpc_record<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > RPC_RECORD_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "ONC-RPC reply",
            bytes: payload.len(),
            max: RPC_RECORD_MAX,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| SpaceError::PayloadTooLarge {
        kind: "ONC-RPC reply",
        bytes: payload.len(),
        max: RPC_RECORD_MAX,
    })?;
    let header = (LAST_FRAGMENT_BIT | len).to_be_bytes();
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Parse an ONC-RPC v2 CALL message into [`RpcCall`].
pub fn parse_rpc_call(record: &[u8]) -> Result<RpcCall<'_>> {
    let mut r = XdrReader::new(record);
    let xid = r.read_u32()?;
    let mtype = r.read_u32()?;
    if mtype != MSG_CALL {
        return Err(SpaceError::Serialization {
            reason: format!("expected ONC-RPC CALL (0), got {mtype}"),
        });
    }
    let rpcvers = r.read_u32()?;
    if rpcvers != RPC_VERSION_2 {
        return Err(SpaceError::Serialization {
            reason: format!("unsupported ONC-RPC version {rpcvers}"),
        });
    }
    let prog = r.read_u32()?;
    let vers = r.read_u32()?;
    let proc_num = r.read_u32()?;

    // Parse credential flavor (`AUTH_NONE = 0`, `AUTH_UNIX = 1`).
    let cred_flavor = r.read_u32()?;
    let cred_body = r.read_opaque(400)?;
    let cred = if cred_flavor == 1 {
        parse_auth_unix(&cred_body).unwrap_or_default()
    } else {
        CallerCred::default()
    };

    // Consume verifier (`flavor`, `opaque`).
    let _verf_flavor = r.read_u32()?;
    let _verf_body = r.read_opaque(400)?;

    let consumed = record.len() - r.remaining();
    Ok(RpcCall {
        xid,
        prog,
        vers,
        proc_num,
        cred,
        args: &record[consumed..],
    })
}

fn parse_auth_unix(body: &[u8]) -> Result<CallerCred> {
    let mut r = XdrReader::new(body);
    let _stamp = r.read_u32()?;
    let _machinename = r.read_opaque(255)?;
    let uid = r.read_u32()?;
    let gid = r.read_u32()?;
    Ok(CallerCred { uid, gid })
}

/// Build an ONC-RPC v2 `MSG_ACCEPTED` reply envelope wrapping `body`.
#[must_use]
pub fn build_accepted_reply(xid: u32, stat: AcceptStat, body: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(24 + body.len());
    w.write_u32(xid);
    w.write_u32(MSG_REPLY);
    w.write_u32(REPLY_MSG_ACCEPTED);
    // AUTH_NONE verifier
    w.write_u32(0);
    w.write_u32(0);
    w.write_u32(stat as u32);
    let mut out = w.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Build an ONC-RPC v2 `PROG_MISMATCH` reply advertising `[low, high]`.
#[must_use]
pub fn build_prog_mismatch_reply(xid: u32, low: u32, high: u32) -> Vec<u8> {
    let mut body = XdrWriter::with_capacity(8);
    body.write_u32(low);
    body.write_u32(high);
    build_accepted_reply(xid, AcceptStat::ProgMismatch, &body.into_bytes())
}
