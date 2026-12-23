//! Named bounds and time limits of the owner-only `NFSv3` endpoint and of the operating system's
//! mount commands.

#![allow(clippy::assertions_on_constants)]

/// Random bytes in a single-use export token (32 hex characters).
pub const EXPORT_TOKEN_BYTES: usize = 16;
/// Longest directory path accepted in a `MOUNTv3` request, in bytes.
pub const EXPORT_PATH_BYTES_MAX: usize = 1_024;
/// Concurrent NFS connections served per mount.
pub const NFS_CONNECTIONS_MAX: usize = 16;
/// Concurrent RPCs per NFS connection. At the limit the server stops reading from the socket.
pub const NFS_INFLIGHT_RPCS_MAX: usize = 128;
/// Portion of those RPCs that may wait for the store, a peer or an inode lock.
pub const NFS_COLD_RPCS_MAX: usize = 96;
/// Pause after a failed accept, in milliseconds.
pub const NFS_ACCEPT_RETRY_DELAY_MS: u64 = 100;
/// Limit on identifying a connecting socket's owner on Linux, in milliseconds.
pub const PEER_LOOKUP_TIMEOUT_MS: u64 = 1_000;
/// Times the socket table is read for a connection that is not in it.
pub const PEER_LOOKUP_ATTEMPTS_MAX: u32 = 3;
/// Longest line accepted from the kernel's socket table, in bytes.
pub const PEER_ROW_BYTES_MAX: usize = 1_024;
/// Limit on the operating system's mount command, in seconds.
pub const OS_MOUNT_TIMEOUT_SECONDS: u64 = 20;
/// Limit on writing back and unmounting a mountpoint, and again on forcing it, in seconds.
pub const OS_UNMOUNT_TIMEOUT_SECONDS: u64 = 10;
/// Limit on ending a mount command that has exceeded its own limit, in milliseconds.
pub const OS_COMMAND_KILL_TIMEOUT_MS: u64 = 500;
/// Longest error output kept from a mount command, in bytes.
pub const OS_COMMAND_OUTPUT_BYTES_MAX: usize = 4_096;
/// Shortest time a revoked server answers `NFS3ERR_STALE` before a forced teardown closes it, in
/// seconds.
pub const NFS_REVOKE_DRAIN_SECONDS: u64 = 2;
/// Attempts of one `CREATE3` that sets a size. An attempt fails if the name has come to stand for
/// another file while it waited. After the last one the request returns `NFS3ERR_JUKEBOX`.
pub const CREATE_ATTEMPTS_MAX: usize = 8;

const _: () = assert!(CREATE_ATTEMPTS_MAX >= 2);
const _: () = assert!(EXPORT_TOKEN_BYTES >= 16);
const _: () = assert!(2 * EXPORT_TOKEN_BYTES < EXPORT_PATH_BYTES_MAX);
const _: () = assert!(NFS_CONNECTIONS_MAX >= 2);
// Warm reads and metadata calls always find a place beside the calls that wait.
const _: () = assert!(NFS_COLD_RPCS_MAX < NFS_INFLIGHT_RPCS_MAX);
const _: () = assert!(NFS_ACCEPT_RETRY_DELAY_MS < PEER_LOOKUP_TIMEOUT_MS);
const _: () = assert!(PEER_LOOKUP_ATTEMPTS_MAX > 0);
