//! Named bounds and timings for `kleya-spaced`.

#![allow(clippy::assertions_on_constants)]

use kleya_core::limits::{
    ROUTE_KEY_READ_TIMEOUT_SECONDS, SESSION_AUTH_TIMEOUT_SECONDS, SPACE_STOP_TIMEOUT_SECONDS,
    UNAUTHENTICATED_RECEIVE_WINDOW_BYTES,
};
use space_core::limits::{
    ACCESS_POLL_SECONDS, ARTIFACT_HEADS_SECONDS, CHUNK_MAX_BYTES, CLAIMS_PER_WORKSPACE_MAX,
    CLAIM_TIMEOUT_SECONDS, COLD_READ_JUKEBOX_SECONDS, CONTROL_FRAME_BYTES_MAX,
    COPY_PROBE_TIMEOUT_SECONDS, HYDRATION_ATTEMPT_TIMEOUT_MS, HYDRATION_ATTEMPT_TOTAL_MS,
    HYDRATION_PREFETCH_INFLIGHT_MAX, HYDRATION_PREFETCH_QUEUED_MAX, INLINE_FILE_BYTES_MAX,
    LEASE_HEARTBEAT_SECONDS, PEER_REFRESH_SECONDS, RECLAIM_QUIET_SECONDS, SHARED_POLL_SECONDS,
};
use space_nfs::limits::{
    NFS_REVOKE_DRAIN_SECONDS, OS_MOUNT_PREPARE_TIMEOUT_SECONDS, OS_MOUNT_TABLE_TIMEOUT_SECONDS,
    OS_MOUNT_TIMEOUT_SECONDS, OS_UNMOUNT_TIMEOUT_SECONDS,
};
use std::time::Duration;

/// Binary revision reported to `kleyad` and peers (printable ASCII, `1..=64` bytes).
pub const DAEMON_REVISION: &str = env!("KLEYA_REVISION");

/// `kleya/space/1` inner tunnel wire revision.
pub const WIRE_REVISION: &str = "kleya-space-wire-v1";

/// Minimum jittered reconnect delay to `kleyad.sock` (200 ms).
pub const BUS_RECONNECT_MIN: Duration = Duration::from_millis(200);

/// Maximum jittered reconnect delay to `kleyad.sock` (2 s).
pub const BUS_RECONNECT_MAX: Duration = Duration::from_secs(2);

/// Bound on one plaintext handshake frame (`WireHello` with a full `SpaceGrant`).
pub const HANDSHAKE_FRAME_BYTES_MAX: usize = 32 * 1024;

/// Bound on one sealed wire frame (one zstd chunk frame plus slack).
pub const WIRE_FRAME_BYTES_MAX: usize = CHUNK_MAX_BYTES + 64 * 1024;

/// Plaintext bytes per `.snap` data frame on `FETCH_SNAPSHOT` streams.
pub const SNAPSHOT_STREAM_FRAME_BYTES: usize = 64 * 1024;

/// Deadline for the full inner post-quantum handshake, on the listener with its report to
/// `kleyad`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadline for one `FETCH_CHUNKS` / `FETCH_SNAPSHOT` exchange.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an attempt to get a chunk from one source may bring nothing, with the opening of its
/// stream.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(HYDRATION_ATTEMPT_TIMEOUT_MS);

/// How long such an attempt may last while bytes arrive.
pub const ATTEMPT_TOTAL_TIMEOUT: Duration = Duration::from_millis(HYDRATION_ATTEMPT_TOTAL_MS);

/// Deadline for `kleyad` to open a stream to a peer.
///
/// A peer limits how many streams are open at once, and so many are never needed here: chunk
/// requests that bring nothing end after [`ATTEMPT_TIMEOUT`]. A peer that lets this host open none
/// for that long is of no use, and the session is ended and dialed again.
pub const STREAM_OPEN_TIMEOUT: Duration = ATTEMPT_TIMEOUT;

/// Deadline for listing `peers/`, and for reading one presence record.
pub const PEER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Presence records that are read side by side.
pub const PEER_READ_CONCURRENCY: usize = 16;

/// Presence records considered in one refresh, the ones stored last first.
pub const PEER_RECORDS_MAX: usize = 1_024;

/// Deadline for reaching one peer that was found in `peers/`, with the inner handshake.
pub const PEER_DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Shortest wait before a peer whose session has ended is dialed once more, after a first dial at
/// once has failed. It doubles each time.
pub const PEER_REDIAL_BACKOFF_MIN: Duration = Duration::from_secs(1);

/// Longest such wait. After that only the refresh dials the peer.
pub const PEER_REDIAL_BACKOFF_MAX: Duration = Duration::from_secs(PEER_REFRESH_SECONDS / 2);

/// How long a session has to last for the peer to be dialed at once when it ends.
pub const PEER_SESSION_STEADY: Duration = Duration::from_secs(PEER_REFRESH_SECONDS);

/// Addresses in one presence record, and how many of them a dial uses.
pub const PEER_ADDRS_MAX: usize = 16;

/// Deadline for asking `kleyad` for the addresses of this host.
pub const HOST_INFO_TIMEOUT: Duration = Duration::from_secs(2);

/// Deadline for listing `packlets/`, which takes one request for every 1,000 packlets.
pub const PACKLET_LIST_TIMEOUT: Duration = Duration::from_secs(60);

/// Deadline for one local control-socket request/response exchange.
pub const IPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for `git cat-file` during `verify-commit`.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Deadline of a command that walks the repository, or adds a pack to it.
pub const REPO_TOOL_TIMEOUT: Duration = Duration::from_secs(600);

/// Time for all commands together that find out what a snapshot contributes. The files of the
/// workspace wait for them, and without an answer more objects are stored than necessary.
pub const CONTRIBUTION_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// Processes of Git that answer at the same time which of two commits contains the other, when a
/// workspace is taken over.
pub const ANCESTRY_QUESTIONS_AT_ONCE: usize = 8;

/// How often Git is asked at most to find out which refs of one contribution lead to a commit that
/// is missing. The refs that are left then count as such.
pub const CONNECTIVITY_CHECKS_MAX: usize = 1_024;

/// Concurrent operations of `jj` that a snapshot can contribute.
pub const JJ_HEADS_MAX: usize = 16;

/// Time for all `jj` commands of one look that makes the managed setting. Flushes and clients wait
/// for them.
pub const JJ_SETTING_TIMEOUT: Duration = Duration::from_secs(5);

/// Most symbolic links between the name `jj` and its program. Package managers make one or two.
pub const JJ_LINKS_MAX: usize = 8;

/// Largest `.jj/repo` or `config-id` that is read for that setting (1 KiB). So small a file comes
/// with its entry, and reading it never waits for the bucket.
pub const JJ_POINTER_BYTES_MAX: u64 = 1_024;

/// How long to wait before a `jj` that has reported an error is asked once more. The kernel of a Mac
/// can still go on for a moment by what was in a workspace before.
pub const JJ_SETTING_PAUSE: Duration = Duration::from_millis(500);

/// How long a repository in which that has failed is left alone.
pub const JJ_SETTING_RETRY: Duration = Duration::from_secs(SHARED_POLL_SECONDS);

/// Maximum raw commit object size read from `git cat-file commit` (4 MiB).
pub const COMMIT_OBJECT_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Maximum concurrently connected outbound peers per daemon.
pub const OUTBOUND_PEERS_MAX: usize = 64;

/// Maximum concurrently tracked inbound peer sessions per daemon.
pub const INBOUND_SESSIONS_MAX: usize = 256;

/// Maximum retained peer control frames for status and diagnostics.
pub const CONTROL_LOG_MAX: usize = 1_024;

/// Wait for `kleyad` to answer while the Space is suspended or torn down. Its mount and keys must
/// not outlast the grant because `kleyad` hangs.
pub const KLEYAD_FAREWELL_TIMEOUT: Duration = Duration::from_secs(2);
/// Wait for the answer to a registration that is under way when the daemon leaves `kleyad`.
pub const REGISTRATION_END_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest wait of an attach for the registration under its route key. A registration that is
/// refused, because `kleyad` still removes the last one, is repeated within `BUS_RECONNECT_MIN`.
pub const REGISTRATION_AGAIN_TIMEOUT: Duration = Duration::from_secs(2);
const _: () = assert!(REGISTRATION_AGAIN_TIMEOUT.as_millis() > 4 * BUS_RECONNECT_MIN.as_millis());
/// Pause between two looks at whether the registration is there.
pub const REGISTRATION_POLL: Duration = Duration::from_millis(10);
// The end of the registration is still sent after it.
const _: () = assert!(REGISTRATION_END_TIMEOUT.as_millis() < KLEYAD_FAREWELL_TIMEOUT.as_millis());

/// Maximum concurrent local connections serviced on `<run>/caps/spaces/<space>.sock`.
pub const IPC_CONNECTIONS_MAX: usize = 64;

/// Sliding replay-detection window size for inbound `kleya/space/1` `stream_id`s.
pub const STREAM_REPLAY_WINDOW_MAX: usize = 4_096;

/// Maximum unsolicited `BusResponse` frames discarded while awaiting an `OpenStream` reply.
pub const UNSOLICITED_BUS_FRAMES_MAX: usize = 64;

/// Parts of a snapshot that are read or stored at the same time.
pub const SNAPSHOT_PARTS_AT_ONCE: usize = 8;

/// How long the peers alone are asked for an object of a snapshot, before the bucket is as well.
pub const SNAPSHOT_PEER_WAIT: Duration = ATTEMPT_TIMEOUT;

/// How long a peer is not asked for snapshots after the bucket was faster in spite of that.
pub const SNAPSHOT_PEER_REST: Duration = Duration::from_secs(60);

/// Maximum directory nesting depth traversed during workspace snapshot build/hydration.
pub const SNAPSHOT_TREE_DEPTH_MAX: usize = 64;

/// Poll cadence for proactive `SpaceGrant` expiry enforcement and key zeroization.
pub const GRANT_EXPIRY_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Time before the end of a grant from which on the kernel is asked again and again to send what
/// programs have written, so that little is left to do when the grant ends.
pub const EARLY_WRITE_BACK_LEAD_SECONDS: u64 = 120;

/// Pause between two of these write-backs.
pub const EARLY_WRITE_BACK_PAUSE: Duration = Duration::from_secs(5);

/// Limit on writing back and unmounting a Space whose grant has ended. All keys but that of the
/// local store are gone by then, and nothing of its content is shown.
pub const LAST_WRITE_BACK_TIMEOUT: Duration = Duration::from_secs(45);

/// Longest time for which a request waits for that. It is then answered while it goes on.
pub const LAST_WRITE_BACK_PATIENCE: Duration = Duration::from_secs(5);

/// Default commit-signing certificate lifetime when the grant allows longer (24 h).
pub const COMMIT_CERT_TTL_SECONDS: u64 = 24 * 60 * 60;

/// Deadline for each store request made while `git` or `jj` waits for a signature.
///
/// After it, the daemon signs with its estimate of the store's time and keeps the attestation in
/// the journal. The whole exchange must fit into [`IPC_TIMEOUT`].
pub const SIGNING_STORE_TIMEOUT: Duration = Duration::from_secs(5);

/// Limit on releasing the lease of a workspace that could not be loaded. The reason has to reach
/// the client within [`IPC_TIMEOUT`].
pub const HAND_BACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Limit on flushing the workspaces that a new grant leaves out, in all. The attach that brings
/// the grant has to end within [`IPC_TIMEOUT`], and what is not stored by then stays on the host.
pub const LEFT_OUT_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// Limit on each request with which a host reads the access record.
///
/// All of a host's reads wait for each other, so one that is never answered must not last.
pub const ACCESS_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Limit on each attempt of the last check before a `strict` workspace is paused.
///
/// A connection that did not outlast the sleep of the host must not use up all the time there is.
pub const LEASE_LAST_CHECK_ATTEMPT: Duration = Duration::from_secs(2);

/// Wait between two attempts of that check.
pub const LEASE_LAST_CHECK_PAUSE: Duration = Duration::from_millis(500);

/// How often the daemon looks whether a heartbeat is due or has taken too long.
pub const LEASE_WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// Wait before a change in `shared/claims/` is tried again.
pub const CLAIM_RETRY_PAUSE: Duration = Duration::from_millis(200);

/// How long a claim is kept whose creator's connection has ended, so that the client can ask for
/// it again. It is released afterwards.
pub const CLAIM_REPEAT_LIMIT: Duration = Duration::from_secs(120);

/// Requests about names in `shared/` that go on at the same time, whether or not a program still
/// waits for them.
pub const NAME_CALLS_MAX: u32 = 128;

/// Requests about names in `shared/` that were carried out and whose client has gone without the
/// answer. A repeated request gets it within [`CLAIM_REPEAT_LIMIT`].
pub const NAME_CALLS_UNTOLD_MAX: usize = 64;

/// Objects below `refs/claims/` that this host keeps in view: those that it shows already, and
/// then the ones stored last.
pub const CLAIM_RECORDS_MAX: usize = 16_384;

/// Claims that `shared/claims/` shows at most, not counting those of this host.
pub const CLAIMS_SHOWN_MAX: usize = 2_048;

/// Maximum number of commit attestations waiting in the journal.
pub const ATTESTATION_JOURNAL_MAX: usize = 4_096;

/// Most characters of an error that the status of a workspace repeats.
pub const FLUSH_ERROR_CHARS_MAX: usize = 1_024;

/// Workspaces that are flushed in the background at the same time.
pub const BACKGROUND_FLUSHES_MAX: usize = 4;

/// Limit on the few requests of a flush that the state of the daemon is held for. They follow
/// others that the store has just answered.
pub const LEASE_UPDATE_TIMEOUT: Duration = Duration::from_secs(15);

/// Wait for flushes that were told to stop. They hold keys until then.
pub const FLUSH_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Interval at which the daemon looks for flushed files whose local extents can be given up.
pub const RECLAIM_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Longest time that sending an announcement to one peer takes. The session of a peer that does not
/// take it by then ends: a part of the frame may be on its way, and nothing can follow that.
pub const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a daemon that gives up the Space goes on telling its peers what it has stored.
pub const LAST_ANNOUNCEMENTS_TIMEOUT: Duration = Duration::from_secs(2);

/// Most replaced heads among the operations of `jj` that one announcement names, so that it fits
/// into a frame. Peers find all of them in the bucket.
pub const ANNOUNCED_REMOVALS_MAX: usize = 256;

/// Least time between two looks at the bucket that peers have asked for, however many of them
/// announce something.
pub const ANNOUNCEMENT_GAP: Duration = Duration::from_secs(1);

/// Least time between two looks for contributions, whatever calls for them.
pub const CONTRIBUTION_PASS_GAP: Duration = Duration::from_secs(1);

/// Longest wait before a contribution that could not be applied is tried again.
pub const CONTRIBUTION_RETRY_MAX: Duration = Duration::from_secs(600);

/// Least time between two passes over the shared slices, however many peers announce one.
pub const SHARED_PASS_GAP: Duration = Duration::from_secs(1);

/// How long the flush of a workspace waits for the shared data that it may refer to. The shared
/// data follows in the background if that takes longer.
pub const SHARED_FIRST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client that attaches a workspace waits for its branches, index and operations. They
/// follow in the background if that takes longer.
pub const ATTACH_RESTORE_WAIT: Duration = Duration::from_secs(8);

/// Limit on storing contributions before an unmount. What is left is stored after it.
pub const TEARDOWN_PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// Files of a quarantine that are fetched at the same time.
pub const RESTORE_FETCHES_MAX: usize = 8;

/// Chunks of a quarantine that all files together ask for ahead of those that they need. Several
/// wait for each place for prefetch, so that one request can bring small ones together, and all fit
/// into the smallest cache with room for what programs read.
pub const RESTORE_CHUNKS_AHEAD: usize = 64;

/// How often a restore looks again at files that programs change meanwhile.
pub const RESTORE_ATTEMPTS_MAX: usize = 5;

/// How often the deletion of a quarantine waits for a Git command that has locked the refs.
pub const QUARANTINE_REFS_ATTEMPTS_MAX: usize = 20;

/// Pause before it looks again.
pub const QUARANTINE_REFS_PAUSE: Duration = Duration::from_millis(100);

/// Branches and artifacts that the refusal to delete a quarantine names.
pub const QUARANTINE_LOST_NAMED_MAX: usize = 5;

/// Bytes per GiB used to convert `SpaceConfig.cache_max_gib`.
pub const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// Directories that a deletion or a count of host files has open at the same time, one in the
/// other.
pub const HOST_FILES_OPEN_DIRS_MAX: usize = 32;

/// How often a directory of host files is emptied again because a program writes to it.
pub const HOST_FILES_DELETE_PASSES_MAX: usize = 4;

/// How often a deletion of host files looks for what it has moved up from deep directories. Each
/// time it gets [`HOST_FILES_OPEN_DIRS_MAX`] directories further down.
pub const HOST_FILES_DELETE_ROUNDS_MAX: usize = 4_096;

/// How often the directory for host files is tried while another daemon has it.
pub const HOST_FILES_OPEN_ATTEMPTS_MAX: usize = 3;

/// Pause before it is tried again.
pub const HOST_FILES_OPEN_PAUSE: Duration = Duration::from_millis(100);

/// How long a request waits for the directory for host files, which can be on a volume that hangs.
pub const HOST_FILES_CREATE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the directory for a workspace is created again because the workspace has changed hands
/// meanwhile.
pub const HOST_FILES_ENV_ATTEMPTS_MAX: usize = 3;

/// How much longer than the time to add up sizes a status waits for the disk.
pub const HOST_FILES_STATUS_SLACK: Duration = Duration::from_secs(1);

/// How long the answer to an unmount waits until the host files are deleted. The daemon goes on
/// with it afterwards.
pub const HOST_FILES_UNMOUNT_WAIT: Duration = Duration::from_secs(5);

/// Time since the beginning of an unmount after which its answer no longer waits for that.
/// `kleyad` gives up a request of another host after [`IPC_TIMEOUT`], and the Space would then
/// not count as unmounted.
pub const HOST_FILES_ANSWER_LIMIT: Duration = Duration::from_secs(20);

/// Requests that wait for the disk of the host files at the same time.
pub const HOST_FILES_TURNS_MAX: usize = 4;

/// How long a daemon that ends waits for that. The next one deletes the rest.
pub const HOST_FILES_LAST_WAIT: Duration = Duration::from_secs(30);

const _: () = assert!(HOST_FILES_OPEN_DIRS_MAX > 1 && HOST_FILES_DELETE_PASSES_MAX > 1);
const _: () = assert!(HOST_FILES_UNMOUNT_WAIT.as_secs() < HOST_FILES_ANSWER_LIMIT.as_secs());
const _: () = assert!(HOST_FILES_ANSWER_LIMIT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(HOST_FILES_TURNS_MAX > 1);
const _: () = assert!(HOST_FILES_LAST_WAIT.as_secs() < SPACE_STOP_TIMEOUT_SECONDS);
const _: () = assert!(BUS_RECONNECT_MIN.as_millis() == 200);
const _: () = assert!(BUS_RECONNECT_MAX.as_millis() == 2_000);
const _: () = assert!(HANDSHAKE_FRAME_BYTES_MAX < WIRE_FRAME_BYTES_MAX);
// `kleyad` must not close a connection whose peer is still within its own deadlines.
const _: () = assert!(
    ROUTE_KEY_READ_TIMEOUT_SECONDS + HANDSHAKE_TIMEOUT.as_secs() < SESSION_AUTH_TIMEOUT_SECONDS
);
const _: () = assert!(HANDSHAKE_FRAME_BYTES_MAX < UNAUTHENTICATED_RECEIVE_WINDOW_BYTES as usize);
const _: () = assert!(CONTROL_FRAME_BYTES_MAX < WIRE_FRAME_BYTES_MAX);
const _: () = assert!(ATTEMPT_TIMEOUT.as_millis() < FETCH_TIMEOUT.as_millis());
const _: () = assert!(SNAPSHOT_PEER_WAIT.as_millis() < FETCH_TIMEOUT.as_millis());
const _: () = assert!(FETCH_TIMEOUT.as_millis() < SNAPSHOT_PEER_REST.as_millis());
const _: () = assert!(ATTEMPT_TOTAL_TIMEOUT.as_millis() <= FETCH_TIMEOUT.as_millis());
const _: () = assert!(HANDSHAKE_TIMEOUT.as_secs() < PEER_DIAL_TIMEOUT.as_secs());
const _: () = assert!(PEER_DIAL_TIMEOUT.as_secs() < PEER_REFRESH_SECONDS);
const _: () = assert!(OUTBOUND_PEERS_MAX <= PEER_RECORDS_MAX);
const _: () = assert!(PEER_REDIAL_BACKOFF_MIN.as_secs() < PEER_REDIAL_BACKOFF_MAX.as_secs());
const _: () = assert!(PEER_REDIAL_BACKOFF_MAX.as_secs() < PEER_SESSION_STEADY.as_secs());
const _: () = assert!(SNAPSHOT_STREAM_FRAME_BYTES < WIRE_FRAME_BYTES_MAX);
const _: () = assert!(2 * SIGNING_STORE_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(2 * HAND_BACK_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () =
    assert!(OS_UNMOUNT_TIMEOUT_SECONDS + LEFT_OUT_FLUSH_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(2 * ARTIFACT_HEADS_SECONDS < IPC_TIMEOUT.as_secs());
const _: () = assert!(ACCESS_READ_TIMEOUT.as_secs() < ACCESS_POLL_SECONDS);
// Two attempts have time to fail before the last one.
const _: () = assert!(
    2 * (LEASE_LAST_CHECK_ATTEMPT.as_millis() + LEASE_LAST_CHECK_PAUSE.as_millis())
        <= (COLD_READ_JUKEBOX_SECONDS * 1_000) as u128
);
const _: () = assert!(LEASE_WATCH_INTERVAL.as_secs() < LEASE_HEARTBEAT_SECONDS);
const _: () =
    assert!(OS_MOUNT_PREPARE_TIMEOUT_SECONDS + OS_MOUNT_TIMEOUT_SECONDS < IPC_TIMEOUT.as_secs());
const _: () = assert!(
    2 * (OS_UNMOUNT_TIMEOUT_SECONDS + OS_MOUNT_TABLE_TIMEOUT_SECONDS) + NFS_REVOKE_DRAIN_SECONDS
        < IPC_TIMEOUT.as_secs()
);
// At least half of the time before systemd kills a stopped daemon is left for the flush, however
// long the mount, the open claims and `kleyad` hold up the steps around it. That one does so for a
// registration under way, for the sessions of peers, and for the end of the registration.
const _: () = assert!(
    2 * (OS_UNMOUNT_TIMEOUT_SECONDS + OS_MOUNT_TABLE_TIMEOUT_SECONDS)
        + NFS_REVOKE_DRAIN_SECONDS
        + CLAIM_TIMEOUT_SECONDS
        + LAST_ANNOUNCEMENTS_TIMEOUT.as_secs()
        + REGISTRATION_END_TIMEOUT.as_secs()
        + 2 * KLEYAD_FAREWELL_TIMEOUT.as_secs()
        <= SPACE_STOP_TIMEOUT_SECONDS / 2
);
// A daemon that is stopped just after the end of a grant still has the time to force the unmount.
const _: () = assert!(
    LAST_WRITE_BACK_TIMEOUT.as_secs()
        + 2 * OS_UNMOUNT_TIMEOUT_SECONDS
        + 2 * OS_MOUNT_TABLE_TIMEOUT_SECONDS
        + REGISTRATION_END_TIMEOUT.as_secs()
        + 2 * KLEYAD_FAREWELL_TIMEOUT.as_secs()
        < SPACE_STOP_TIMEOUT_SECONDS
);
// So has a request to do so, which first waits.
const _: () = assert!(
    LAST_WRITE_BACK_PATIENCE.as_secs()
        + 2 * OS_MOUNT_TABLE_TIMEOUT_SECONDS
        + OS_UNMOUNT_TIMEOUT_SECONDS
        < IPC_TIMEOUT.as_secs()
);
const _: () = assert!(EARLY_WRITE_BACK_PAUSE.as_secs() < EARLY_WRITE_BACK_LEAD_SECONDS);
const _: () = assert!(CONTRIBUTION_PASS_GAP.as_secs() < SHARED_POLL_SECONDS);
const _: () = assert!(SHARED_PASS_GAP.as_secs() < SHARED_POLL_SECONDS);
const _: () = assert!(2 * SHARED_FIRST_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(ANNOUNCEMENT_GAP.as_secs() < SHARED_POLL_SECONDS);
// An id has at most 128 characters and three bytes before them; the names of the fields take less
// than 1,024 bytes.
const _: () =
    assert!((JJ_HEADS_MAX + ANNOUNCED_REMOVALS_MAX) * (3 + 128) + 1_024 <= CONTROL_FRAME_BYTES_MAX);
// A command that revokes credentials waits for it.
const _: () = assert!(2 * ANNOUNCE_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(SHARED_POLL_SECONDS < CONTRIBUTION_RETRY_MAX.as_secs());
// What a restore asks for ahead leaves room for what programs are about to read.
const _: () = assert!(2 * RESTORE_CHUNKS_AHEAD <= HYDRATION_PREFETCH_QUEUED_MAX);
const _: () = assert!(4 * HYDRATION_PREFETCH_INFLIGHT_MAX <= RESTORE_CHUNKS_AHEAD);
const _: () = assert!(RESTORE_FETCHES_MAX <= RESTORE_CHUNKS_AHEAD);
const _: () = assert!(2 * ATTACH_RESTORE_WAIT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(4 * JJ_SETTING_PAUSE.as_millis() < JJ_SETTING_TIMEOUT.as_millis());
const _: () = assert!(
    2 * (JJ_SETTING_TIMEOUT.as_secs() + ATTACH_RESTORE_WAIT.as_secs()) < IPC_TIMEOUT.as_secs()
);
const _: () = assert!(JJ_POINTER_BYTES_MAX <= INLINE_FILE_BYTES_MAX as u64);
const _: () = assert!(2 * TEARDOWN_PUBLISH_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
// A trial whether the host can mount fits into the answer that waits for it.
const _: () = assert!(2 * COPY_PROBE_TIMEOUT_SECONDS < IPC_TIMEOUT.as_secs());
const _: () = assert!(BACKGROUND_FLUSHES_MAX > 0);
const _: () = assert!(LEASE_UPDATE_TIMEOUT.as_secs() < IPC_TIMEOUT.as_secs());
const _: () = assert!(RECLAIM_POLL_INTERVAL.as_secs() < RECLAIM_QUIET_SECONDS);
// Several attempts have time to fail.
const _: () = assert!(10 * CLAIM_RETRY_PAUSE.as_millis() < CLAIM_TIMEOUT_SECONDS as u128 * 1_000);
// A client repeats a request on a new connection long before that.
const _: () = assert!(CLAIM_TIMEOUT_SECONDS < CLAIM_REPEAT_LIMIT.as_secs());
const _: () = assert!(CLAIMS_PER_WORKSPACE_MAX < CLAIMS_SHOWN_MAX);
// As many as programs can wait for, and some that nobody waits for any more.
const _: () = assert!(space_nfs::limits::NFS_COLD_RPCS_MAX < NAME_CALLS_MAX as usize);
const _: () = assert!(NAME_CALLS_UNTOLD_MAX > 0);
const _: () = assert!(CLAIMS_SHOWN_MAX < CLAIM_RECORDS_MAX);
const _: () = assert!(DAEMON_REVISION.len() <= 64);
