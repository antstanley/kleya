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
/// Size of an accepted reply without its result: six numbers, as its verifier is empty.
const ACCEPTED_HEADER_BYTES: usize = 24;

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

/// Reply status: message denied (`1`).
pub const REPLY_MSG_DENIED: u32 = 1;
/// Reason a message was denied: the credential was refused (`1`).
pub const REJECT_AUTH_ERROR: u32 = 1;
/// Credential flavor `AUTH_NONE`.
pub const AUTH_NONE: u32 = 0;
/// Credential flavor `AUTH_SYS`, which carries the caller's uid.
pub const AUTH_SYS: u32 = 1;

/// Largest credential body the protocol allows, in bytes (RFC 5531).
const AUTH_BODY_BYTES_MAX: usize = 400;
/// Largest `machinename` in an `AUTH_SYS` credential, in bytes.
const AUTH_SYS_MACHINE_BYTES_MAX: usize = 255;
/// Most supplementary groups in an `AUTH_SYS` credential.
const AUTH_SYS_GROUPS_MAX: u32 = 16;

/// Why a credential was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AuthStat {
    /// The credential cannot be read.
    BadCred = 1,
    /// The flavor does not identify a user.
    TooWeak = 5,
}

/// Who a request says it is from. Nothing that fails to parse has a uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// Well-formed `AUTH_SYS` credential.
    Sys {
        /// Effective uid of the caller.
        uid: u32,
    },
    /// `AUTH_SYS` credential that cannot be read.
    MalformedSys,
    /// Any other flavor.
    Other,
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
    /// Who the request says it is from.
    pub cred: Credential,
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

    let cred_flavor = r.read_u32()?;
    let cred_len = r.read_u32()? as usize;
    let cred_body = r.read_fixed_opaque(cred_len)?;
    let cred = match cred_flavor {
        AUTH_SYS => parse_auth_sys(cred_body),
        _ => Credential::Other,
    };

    // Consume verifier (`flavor`, `opaque`).
    let _verf_flavor = r.read_u32()?;
    let _verf_body = r.read_opaque(AUTH_BODY_BYTES_MAX)?;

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

fn parse_auth_sys(body: &[u8]) -> Credential {
    if body.len() > AUTH_BODY_BYTES_MAX {
        return Credential::MalformedSys;
    }
    read_auth_sys_uid(body).map_or(Credential::MalformedSys, |uid| Credential::Sys { uid })
}

/// Read an `authsys_parms` structure that fills `body` exactly, and return its uid.
fn read_auth_sys_uid(body: &[u8]) -> Result<u32> {
    let mut r = XdrReader::new(body);
    let _stamp = r.read_u32()?;
    let _machinename = r.read_opaque(AUTH_SYS_MACHINE_BYTES_MAX)?;
    let uid = r.read_u32()?;
    let _gid = r.read_u32()?;
    let groups = r.read_u32()?;
    if groups > AUTH_SYS_GROUPS_MAX {
        return Err(SpaceError::Serialization {
            reason: format!("AUTH_SYS credential lists {groups} groups"),
        });
    }
    for _ in 0..groups {
        let _gid = r.read_u32()?;
    }
    if r.remaining() != 0 {
        return Err(SpaceError::Serialization {
            reason: "AUTH_SYS credential has trailing bytes".into(),
        });
    }
    Ok(uid)
}

/// Build an ONC-RPC v2 `MSG_DENIED` reply that refuses the credential.
#[must_use]
pub fn build_auth_error_reply(xid: u32, stat: AuthStat) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(20);
    w.write_u32(xid);
    w.write_u32(MSG_REPLY);
    w.write_u32(REPLY_MSG_DENIED);
    w.write_u32(REJECT_AUTH_ERROR);
    w.write_u32(stat as u32);
    w.into_bytes()
}

/// Build an ONC-RPC v2 `MSG_ACCEPTED` reply envelope wrapping `body`.
#[must_use]
pub fn build_accepted_reply(xid: u32, stat: AcceptStat, body: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(ACCEPTED_HEADER_BYTES + body.len());
    w.write_u32(xid);
    w.write_u32(MSG_REPLY);
    w.write_u32(REPLY_MSG_ACCEPTED);
    // AUTH_NONE verifier
    w.write_u32(0);
    w.write_u32(0);
    w.write_u32(stat as u32);
    let mut out = w.into_bytes();
    assert_eq!(out.len(), ACCEPTED_HEADER_BYTES);
    out.extend_from_slice(body);
    out
}

/// The status with which the result of an NFS procedure begins, if `reply` was built by
/// [`build_accepted_reply`] and has a result.
pub(crate) fn nfs_status(reply: &[u8]) -> Option<u32> {
    let result = reply.get(ACCEPTED_HEADER_BYTES..)?;
    result
        .first_chunk()
        .map(|status| u32::from_be_bytes(*status))
}

/// Build an ONC-RPC v2 `PROG_MISMATCH` reply advertising `[low, high]`.
#[must_use]
pub fn build_prog_mismatch_reply(xid: u32, low: u32, high: u32) -> Vec<u8> {
    let mut body = XdrWriter::with_capacity(8);
    body.write_u32(low);
    body.write_u32(high);
    build_accepted_reply(xid, AcceptStat::ProgMismatch, &body.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_sys(uid: u32, machine: &str, groups: u32) -> Vec<u8> {
        let mut w = XdrWriter::new();
        w.write_u32(7);
        w.write_string(machine);
        w.write_u32(uid);
        w.write_u32(uid);
        w.write_u32(groups);
        for group in 0..groups {
            w.write_u32(group);
        }
        w.into_bytes()
    }

    fn credential_of(flavor: u32, body: &[u8]) -> Credential {
        let mut w = XdrWriter::new();
        for word in [9, MSG_CALL, RPC_VERSION_2, 100_003, 3, 1, flavor] {
            w.write_u32(word);
        }
        w.write_opaque(body);
        w.write_u32(AUTH_NONE);
        w.write_opaque(&[]);
        w.write_u32(0xfeed);
        let record = w.into_bytes();
        let call = parse_rpc_call(&record).unwrap();
        assert_eq!(call.args, 0xfeed_u32.to_be_bytes());
        call.cred
    }

    #[test]
    fn a_well_formed_auth_sys_credential_names_its_uid() {
        for uid in [0, 501, u32::MAX] {
            for groups in [0, 1, 16] {
                let body = auth_sys(uid, "host", groups);
                assert_eq!(credential_of(AUTH_SYS, &body), Credential::Sys { uid });
            }
        }
        let longest = auth_sys(5, &"m".repeat(255), 16);
        assert_eq!(
            credential_of(AUTH_SYS, &longest),
            Credential::Sys { uid: 5 }
        );
    }

    #[test]
    fn malformed_and_foreign_credentials_have_no_uid() {
        let whole = auth_sys(0, "host", 2);
        for len in (0..whole.len()).step_by(4) {
            let cut = credential_of(AUTH_SYS, &whole[..len]);
            assert_eq!(cut, Credential::MalformedSys, "{len}");
        }
        let mut trailing = whole.clone();
        trailing.extend_from_slice(&[0; 4]);
        for body in [
            trailing,
            auth_sys(0, "host", 17),
            auth_sys(0, &"m".repeat(256), 0),
            vec![0; AUTH_BODY_BYTES_MAX + 4],
        ] {
            assert_eq!(credential_of(AUTH_SYS, &body), Credential::MalformedSys);
        }
        for flavor in [AUTH_NONE, 2, 3, 6, u32::MAX] {
            assert_eq!(credential_of(flavor, &whole), Credential::Other, "{flavor}");
        }
    }

    #[test]
    fn a_denied_reply_has_no_result() {
        let reply = build_auth_error_reply(9, AuthStat::TooWeak);
        let words: Vec<u8> = [9_u32, 1, 1, 1, 5]
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect();
        assert_eq!(reply, words);
        assert_eq!(build_auth_error_reply(9, AuthStat::BadCred)[19], 1);
    }
}
