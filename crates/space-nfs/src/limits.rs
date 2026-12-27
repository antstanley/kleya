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
/// Portion of those RPCs that may wait for the store, a peer or an inode lock. A write that waits
/// only for local changes of the same file does not count.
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
/// Limit on removing the mount of a daemon that has ended without unmounting, in seconds.
///
/// `umount -f` of macOS waits 10 s for the server that is gone before it removes the mount.
pub const OS_LEFT_UNMOUNT_TIMEOUT_SECONDS: u64 = 15;
/// Times that the waiting calls of a mount are ended before it is removed, where the kernel cannot
/// be told to refuse all calls.
pub const FORCE_ATTEMPTS_MAX: usize = 8;
/// Pause before a mount is forced again, in milliseconds.
pub const FORCE_PAUSE_MS: u64 = 250;
/// Limit on finding out whether a mount has a server, in milliseconds.
pub const SERVER_PROBE_TIMEOUT_MS: u64 = 1_000;
/// Time that programs have to let go of a mount that was removed by force, in milliseconds.
pub const STUCK_MOUNT_SETTLE_MS: u64 = 1_000;
/// Pause between two looks at whether they have, in milliseconds.
pub const STUCK_MOUNT_POLL_MS: u64 = 50;
/// Limit on ending a mount command that has exceeded its own limit, in milliseconds.
pub const OS_COMMAND_KILL_TIMEOUT_MS: u64 = 500;
/// Limit on reading the mount table after an unmount, for which macOS runs a command, in seconds.
/// Something counts as mounted if the table is not there by then.
pub const OS_MOUNT_TABLE_TIMEOUT_SECONDS: u64 = 3;
/// Limit on reading the mount table before a mount, in seconds. Without the table nothing is
/// mounted, so this is longer: the command has taken more than 3 s on a busy machine.
pub const OS_MOUNT_PREPARE_TIMEOUT_SECONDS: u64 = 8;
/// Longest error output kept from a mount command, in bytes.
pub const OS_COMMAND_OUTPUT_BYTES_MAX: usize = 4_096;
/// Shortest time a revoked server answers `NFS3ERR_STALE` before a forced teardown closes it, in
/// seconds.
pub const NFS_REVOKE_DRAIN_SECONDS: u64 = 2;
/// Attempts of one `CREATE3` that sets a size. An attempt fails if the name has come to stand for
/// another file while it waited. After the last one the request returns `NFS3ERR_JUKEBOX`.
pub const CREATE_ATTEMPTS_MAX: usize = 8;
/// Names that are tried for a file that cannot have its own.
pub const CONFLICT_NAMES_MAX: usize = 1_024;
/// Directories that one transaction of the local store keeps decoded.
pub const TX_LISTINGS_MAX: usize = 256;
/// Names in a path through which it is followed. Deeper files are read-only on a mount, and are
/// not taken over from a local copy.
pub const PATH_DEPTH_MAX: usize = 128;
/// Content of one file of a local copy that is held in memory until it is stored, in bytes (1 MiB).
/// That of a larger file goes into extents that nobody can see yet.
pub const TAKEN_MEMORY_BYTES_MAX: u64 = 1024 * 1024;
/// Part of a file that is read from the local store and written to the disk at once, in bytes
/// (1 MiB). A chunk that has to be fetched is a part of its own.
pub const DISK_PIECE_BYTES: usize = 1024 * 1024;
/// Files of a local copy after which a transaction that can be split is full.
pub const TAKEN_BATCH_FILES: usize = 256;
/// Content in memory after which it is, in bytes (8 MiB).
pub const TAKEN_BATCH_BYTES: u64 = 8 * 1024 * 1024;
/// How long a file that a restore has replaced can still be written to by programs that have it
/// open, in seconds. Linux sends what it has cached after 30 s, and a restore asks for it.
pub const REPLACED_KEPT_SECONDS: u64 = 600;

/// Chunks from which on the list of a file stays decoded in memory after it was read. A file has
/// that many at about 16 MiB.
pub const DECODED_LIST_CHUNKS_MIN: usize = 256;
/// Chunks in all lists that stay decoded, of which each takes 48 bytes. The largest file has no
/// more.
pub const DECODED_CHUNKS_MAX: usize = 1_048_576;

/// Free space that a write to a file leaves on the volume of the local store, in bytes (64 MiB).
/// Files can then still be removed, and edits be flushed, which takes new records.
pub const STORE_RESERVE_BYTES: u64 = 64 * 1024 * 1024;
/// Free space without which the store's database is not written at all, in bytes (16 MiB). A
/// write that fails for want of space would make the database unusable until it is opened again.
pub const STORE_RECORDS_BYTES: u64 = 16 * 1024 * 1024;
/// Space for the record of one inode that a transaction changes, in bytes, with the pages of the
/// database that are copied for it. Measured: 694 for each of 20,000 files in one directory.
pub const STORE_INODE_RECORD_BYTES: u64 = 1024;
/// Size of the file whose space is given up when a file is to be removed and something else has
/// filled the volume, in bytes (32 MiB).
pub const STORE_RESERVE_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Longest time that a change which nobody waits for is not on the disk, in milliseconds, unless
/// the disk is slower.
pub const STORE_SYNC_DELAY_MS: u64 = 1_000;
/// Changes from which on the store is synced without waiting for that time. Until then the
/// database cannot use the space of older rows again.
pub const STORE_SYNC_AT_CHANGES: u64 = 256;
/// Changes from which on the pages of the database are synced once before writers are held up for
/// the sync that makes them durable. For fewer, a second sync takes longer than it saves.
pub const STORE_SYNC_AHEAD_CHANGES: u64 = 32;
/// Extents, new and replaced ones, from which on the store is synced without waiting (8 MiB).
pub const STORE_SYNC_AT_EXTENTS: usize = 128;
/// Changes that are not on the disk from which on a write waits for it, whatever its client asks.
pub const STORE_BACKLOG_CHANGES_MAX: u64 = 1_024;
/// The same for extents (32 MiB).
pub const STORE_BACKLOG_EXTENTS_MAX: usize = 512;
/// Extents that are synced at the same time. File systems sync them together.
pub const STORE_SYNC_THREADS: usize = 16;
/// Read at once when a store is copied or compared, in bytes (1 MiB).
pub const STORE_COPY_BUFFER_BYTES: usize = 1_048_576;
/// Memory for pages of the database that holds the cache's records, in bytes (4 MiB).
pub const CACHE_RECORDS_MEMORY_BYTES: usize = 4 * 1024 * 1024;
/// Locks for the files of the cache, each for the chunks whose digests share a first byte modulo
/// this number.
pub const CACHE_FILE_LOCKS: usize = 64;
/// Chunks that one step of an eviction removes. The key is not held for longer than a step.
pub const CACHE_EVICT_STEP_CHUNKS: usize = 64;
/// Least free space that is made for a file which the volume had no room for, in bytes (1 MiB).
pub const CACHE_EVICT_RETRY_BYTES: u64 = 1024 * 1024;
/// Time that a volume has to report the space of removed files as free, in milliseconds.
pub const CACHE_SPACE_SETTLE_MS: u64 = 1_000;
/// Pause between two looks at the free space within that time, in milliseconds.
pub const CACHE_SPACE_POLL_MS: u64 = 10;
/// Files whose stored content is noted in one transaction after a flush. No name or file can be
/// changed meanwhile.
pub const FLUSHED_BATCH_FILES: usize = 256;
/// Bytes at the beginning of an unfinished Git pack that tell whose it is. The header alone is the
/// same for many packs.
pub const PACK_BEGIN_BYTES_MIN: usize = 64;
/// Files whose local extents one transaction gives up.
pub const RECLAIM_BATCH_FILES: usize = 64;
/// Files that are looked at to make space for one change on a full volume.
pub const RECLAIM_SCAN_FILES_MAX: usize = 4_096;

const _: () = assert!(RECLAIM_BATCH_FILES < RECLAIM_SCAN_FILES_MAX);
const _: () = assert!(CREATE_ATTEMPTS_MAX >= 2);
const _: () = assert!(CONFLICT_NAMES_MAX >= 2);
const _: () = assert!(TX_LISTINGS_MAX > 0);
const _: () = assert!(TAKEN_BATCH_FILES > 0 && TAKEN_MEMORY_BYTES_MAX <= TAKEN_BATCH_BYTES);
const _: () = assert!(TAKEN_MEMORY_BYTES_MAX <= space_core::limits::FILE_BYTES_MAX);
// What a full batch writes fits into the space that writes to files leave free.
const _: () = assert!(TAKEN_BATCH_BYTES + TAKEN_MEMORY_BYTES_MAX < STORE_RESERVE_BYTES);
const _: () = assert!(REPLACED_KEPT_SECONDS > 2 * 30);
const _: () = assert!(STORE_SYNC_THREADS > 0 && STORE_SYNC_THREADS <= STORE_SYNC_AT_EXTENTS);
const _: () = assert!(STORE_SYNC_AHEAD_CHANGES < STORE_SYNC_AT_CHANGES);
// Writers that go on while the store is synced do not reach the limit at once.
const _: () = assert!(2 * STORE_SYNC_AT_CHANGES <= STORE_BACKLOG_CHANGES_MAX);
const _: () = assert!(2 * STORE_SYNC_AT_EXTENTS <= STORE_BACKLOG_EXTENTS_MAX);
// What waits to be deleted fits into the space that writes to files leave free.
const _: () = assert!(
    STORE_BACKLOG_EXTENTS_MAX as u64 * space_core::limits::LOCAL_EXTENT_BYTES as u64
        <= STORE_RESERVE_BYTES
);
const _: () = assert!(EXPORT_TOKEN_BYTES >= 16);
const _: () = assert!(2 * EXPORT_TOKEN_BYTES < EXPORT_PATH_BYTES_MAX);
const _: () = assert!(NFS_CONNECTIONS_MAX >= 2);
// Warm reads and metadata calls always find a place beside the calls that wait.
const _: () = assert!(NFS_COLD_RPCS_MAX < NFS_INFLIGHT_RPCS_MAX);
const _: () = assert!(NFS_ACCEPT_RETRY_DELAY_MS < PEER_LOOKUP_TIMEOUT_MS);
const _: () = assert!(PEER_LOOKUP_ATTEMPTS_MAX > 0);
// The file is written again although writes to files have used all that they may.
const _: () = assert!(STORE_RESERVE_FILE_BYTES + STORE_RECORDS_BYTES <= STORE_RESERVE_BYTES);
// Opening the store and removing a file have room once the file is deleted.
const _: () = assert!(2 * STORE_RECORDS_BYTES <= STORE_RESERVE_FILE_BYTES);
const _: () = assert!(DECODED_LIST_CHUNKS_MIN > 1);
const _: () = assert!(
    space_core::limits::FILE_BYTES_MAX / space_core::limits::CHUNK_MIN_BYTES as u64
        <= DECODED_CHUNKS_MAX as u64
);
const _: () = assert!(CACHE_EVICT_STEP_CHUNKS > 0);
const _: () = assert!(OS_MOUNT_TABLE_TIMEOUT_SECONDS < OS_MOUNT_PREPARE_TIMEOUT_SECONDS);
// Time is left for the mount command, which shares its limit with the reading before it.
const _: () = assert!(2 * OS_MOUNT_PREPARE_TIMEOUT_SECONDS < OS_MOUNT_TIMEOUT_SECONDS);
// Apple's 10 s, and time to list the mounts before and after.
const _: () = assert!(OS_LEFT_UNMOUNT_TIMEOUT_SECONDS > 10 + OS_MOUNT_TABLE_TIMEOUT_SECONDS);
const _: () =
    assert!(2 * FORCE_ATTEMPTS_MAX as u64 * FORCE_PAUSE_MS < 1_000 * OS_UNMOUNT_TIMEOUT_SECONDS);
const _: () = assert!(CACHE_FILE_LOCKS > 0 && CACHE_FILE_LOCKS <= 256);
const _: () = assert!(CACHE_SPACE_POLL_MS < CACHE_SPACE_SETTLE_MS);
const _: () = assert!(CACHE_EVICT_RETRY_BYTES >= space_core::limits::CHUNK_MAX_BYTES as u64);
const _: () =
    assert!(CACHE_SPACE_SETTLE_MS < 1_000 * space_core::limits::CACHE_RECENCY_PERSIST_SECONDS);
