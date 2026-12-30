//! Named bounds and compile-time invariants for `kleya-space`.

#![allow(clippy::assertions_on_constants)]

/// Maximum byte length of a `SpaceName`.
pub const SPACE_NAME_BYTES_MAX: usize = 63;
/// Maximum byte length of a `WorkspaceName`.
pub const WORKSPACE_NAME_BYTES_MAX: usize = 63;

/// Raw byte length of a `BLAKE3` digest.
pub const BLAKE3_DIGEST_BYTES: usize = 32;
/// Lowercase hex length of a `BLAKE3` digest.
pub const BLAKE3_DIGEST_HEX_LEN: usize = 64;
/// Lowercase hex length of an `IrohEndpointId`.
pub const IROH_ENDPOINT_ID_HEX_LEN: usize = 64;

/// Raw byte length of an `ML-DSA-65` public key.
pub const ML_DSA_65_PUB_BYTES: usize = 1_952;
/// Raw byte length of an `ML-DSA-65` signature.
pub const ML_DSA_65_SIG_BYTES: usize = 3_309;
/// Raw byte length of an `ML-DSA-65` FIPS 204 seed.
pub const ML_DSA_65_SEED_BYTES: usize = 32;
/// Raw byte length of an `Ed25519` public key.
pub const ED25519_PUB_BYTES: usize = 32;
/// Raw byte length of an `Ed25519` signature.
pub const ED25519_SIG_BYTES: usize = 64;
/// Raw byte length of an `Ed25519` seed.
pub const ED25519_SEED_BYTES: usize = 32;

/// Raw byte length of an `ML-KEM-768` encapsulation key.
pub const ML_KEM_768_EK_BYTES: usize = 1_184;
/// Raw byte length of an `ML-KEM-768` ciphertext.
pub const ML_KEM_768_CT_BYTES: usize = 1_088;
/// Raw byte length of an `ML-KEM-768` shared secret.
pub const ML_KEM_768_SS_BYTES: usize = 32;

/// Standard base64 length of an `ML-DSA-65` public key (1952 bytes -> 2604 chars).
pub const ML_DSA_65_PUB_B64_LEN: usize = 2_604;
/// Standard base64 length of an `Ed25519` public key (32 bytes -> 44 chars).
pub const ED25519_PUB_B64_LEN: usize = 44;
/// Standard base64 length of an `ML-DSA-65` signature (3309 bytes -> 4412 chars).
pub const ML_DSA_65_SIG_B64_LEN: usize = 4_412;
/// Standard base64 length of an `Ed25519` signature (64 bytes -> 88 chars).
pub const ED25519_SIG_B64_LEN: usize = 88;
/// Standard base64 length of an `ML-KEM-768` encapsulation key (1184 bytes -> 1580 chars).
pub const ML_KEM_768_EK_B64_LEN: usize = 1_580;
/// Standard base64 length of an `ML-KEM-768` ciphertext (1088 bytes -> 1452 chars).
pub const ML_KEM_768_CT_B64_LEN: usize = 1_452;

/// `ChaCha20-Poly1305` symmetric key length in bytes.
pub const AEAD_KEY_BYTES: usize = 32;
/// Per-object random salt length in bytes.
pub const AEAD_SALT_BYTES: usize = 32;
/// `ChaCha20-Poly1305` nonce length in bytes.
pub const AEAD_NONCE_BYTES: usize = 12;
/// `ChaCha20-Poly1305` authentication tag length in bytes.
pub const AEAD_TAG_BYTES: usize = 16;

/// Files at or below this size ride inline in `InodeEntry`, in bytes. Every flush uploads the
/// listing of the whole tree again, but a chunk only once.
pub const INLINE_FILE_BYTES_MAX: usize = 1_024;
/// Maximum standard base64 length for an inline file (`ceil(1024 / 3) * 4`).
pub const INLINE_FILE_B64_MAX: usize = 1_368;
/// Files at or below 64 KiB store one `Blake3Digest` without `FastCDC`.
pub const SINGLE_CHUNK_BYTES_MAX: usize = 65_536;
/// `FastCDC` minimum chunk size in bytes (16 KiB).
pub const CHUNK_MIN_BYTES: usize = 16_384;
/// `FastCDC` target average chunk size in bytes (64 KiB).
pub const CHUNK_AVG_BYTES: usize = 65_536;
/// `FastCDC` hard maximum chunk size in bytes (256 KiB).
pub const CHUNK_MAX_BYTES: usize = 262_144;
/// Fixed plaintext slice size per AEAD-sealed extent block in the local upper store (64 KiB).
pub const LOCAL_EXTENT_BYTES: usize = 65_536;
/// Largest file in a Space in bytes (16 GiB).
///
/// At the average chunk size its manifest has 262,144 entries, which fit into one snapshot.
pub const FILE_BYTES_MAX: u64 = 17_179_869_184;
/// Mode bits a file or directory in a Space can have. Setuid and setgid are not among them.
pub const MODE_MASK: u32 = 0o1777;
/// Bundled `.spack` size threshold in bytes (8 MiB).
pub const PACKLET_TARGET_BYTES: usize = 8_388_608;
/// Bundled `.spack` hard size ceiling in bytes (16 MiB).
pub const PACKLET_MAX_BYTES: usize = 16_777_216;
/// Raw byte length of a key generation's `KeyId`.
pub const KEY_ID_BYTES: usize = 16;
/// Unencrypted `.spack` framing prefix length (`SPK\x01` + 4-byte BE header len + 32-byte salt
/// + 16-byte key ID).
pub const PACKLET_PREFIX_BYTES: usize = 56;
/// 4-byte magic + version prefix for `.spack` objects.
pub const PACKLET_MAGIC: [u8; 4] = *b"SPK\x01";

/// Time without an edit after which a workspace is flushed, in milliseconds.
pub const SNAPSHOT_DEBOUNCE_MS: u64 = 350;
/// Shortest time between the beginnings of two background flushes of a workspace, in seconds.
pub const FLUSH_INTERVAL_MIN_SECONDS: u64 = 10;
/// That time is also at least this many times what uploading the last `.snap` took, so listings
/// take at most a quarter of the connection.
pub const FLUSH_SNAPSHOT_GAP_FACTOR: u32 = 4;
/// Most that the upload time of the `.snap` delays the next background flush, in seconds.
pub const FLUSH_INTERVAL_MAX_SECONDS: u64 = 300;
/// Age of the oldest unflushed edit at which a workspace that is never quiet is flushed, in
/// seconds.
pub const FLUSH_DELAY_MAX_SECONDS: u64 = 30;
/// Local copy: shortest time between two passes, in seconds.
pub const COPY_PASS_GAP_MIN_SECONDS: u64 = 2;
/// Local copy: that time as a multiple of the last pass, and the time between two readings of a
/// file as a multiple of the last one.
pub const COPY_PASS_GAP_FACTOR: u32 = 10;
/// Local copy: longest time between two passes, in seconds.
pub const COPY_PASS_GAP_MAX_SECONDS: u64 = 30;
/// Local copy: shortest time between two write-backs in the background, in seconds.
pub const COPY_SETTLE_SECONDS: u64 = 60;
/// Local copy: readings of a file, or of the state of Git, that changes, in one pass.
pub const COPY_READ_ATTEMPTS_MAX: u32 = 3;
/// Local copy: time after which a file that never keeps still is stored as it was read, in seconds.
pub const COPY_UNSTEADY_SECONDS: u64 = 60;
/// Local copy: files that the status names because they are not stored.
pub const COPY_PROBLEMS_MAX: usize = 64;
/// Local copy: length of the paths of these files together, in bytes (8 KiB).
pub const COPY_PROBLEMS_BYTES_MAX: usize = 8_192;
/// Local copy: names that are copied in for one attach, objects of Git included.
pub const COPY_FILES_MAX: u64 = 1_000_000;
/// Local copy: chunks that are asked for ahead of the one that is being written.
pub const COPY_FETCHES_MAX: usize = 64;
/// Local copy: pause before a chunk that the bucket has not given is asked for again, in
/// milliseconds.
pub const COPY_FETCH_RETRY_MS: u64 = 1_000;
/// Local copy: how long to wait for the clock of the file system to move, in milliseconds. Its
/// ticks are 1 to 10 ms long.
pub const COPY_CLOCK_WAIT_MS: u64 = 1_000;
/// Local copy: limit on the pass of a flush, a release or a plain unmount, in seconds.
pub const COPY_FLUSH_PASS_TIMEOUT_SECONDS: u64 = 600;
/// Local copy: limit on both last passes together after a stop signal and with `--force`, in
/// seconds.
pub const COPY_LAST_PASS_TIMEOUT_SECONDS: u64 = 45;
/// Local copy: largest record that is read, in bytes. A path of 4,096 can have six for each when
/// it is escaped.
pub const COPY_RECORD_BYTES_MAX: u64 = 32 * 1_024;
/// Local copy: characters of the last error in its status.
pub const COPY_ERROR_CHARS_MAX: usize = 1_024;
/// Most names that a local copy tries for a file, or a tree of files, that it keeps beside others.
pub const COPY_KEPT_ASIDE_MAX: u32 = 10_000;
/// Longest wait before a failed background flush is repeated, in seconds. It starts at one second
/// and doubles.
pub const FLUSH_RETRY_MAX_SECONDS: u64 = 60;
/// Time since the last change of a flushed file after which its local extents are given up, in
/// seconds.
pub const RECLAIM_QUIET_SECONDS: u64 = 600;
/// Longest time that `kleya space init` waits for each of its two worker requests, in seconds.
pub const INIT_WORKER_SECONDS: u64 = 60;
/// Longest time that the worker spends on storing the manifest of a new Space, in seconds.
pub const INIT_UPLOAD_SECONDS: u64 = 30;
/// Longest time that it then spends on reading what is there, if the upload was not confirmed,
/// in seconds.
pub const INIT_READ_BACK_SECONDS: u64 = 15;
/// Records under each of `roots/`, `leases/` and `peers/` that the worker opens to find out
/// whether a prefix without a manifest is of the Space that `init` is to finish.
pub const INIT_RECORDS_READ_MAX: usize = 8;
/// Interval at which a holder checks each of its stored leases, and limit on one check, in
/// seconds.
pub const LEASE_HEARTBEAT_SECONDS: u64 = 20;
/// Longest time without a successful lease check before a `strict` workspace is paused, in
/// seconds.
pub const LEASE_STRICT_GRACE_SECONDS: u64 = 120;
/// Interval at which `kleya space exec` checks its workspace, in seconds.
pub const EXEC_LEASE_POLL_SECONDS: u64 = 2;
/// Interval at which it looks for a build that waits for itself, in seconds. It tells of one that
/// two looks have found.
pub const EXEC_STUCK_LOOK_SECONDS: u64 = 10;
const _: () = assert!(EXEC_STUCK_LOOK_SECONDS >= EXEC_LEASE_POLL_SECONDS);
/// Time between `SIGTERM` and `SIGKILL` for the child of a paused or fenced workspace, in seconds.
pub const EXEC_STOP_GRACE_SECONDS: u64 = 10;
/// Longest time that `kleya space exec` waits for the version and the paths of `jj`, in seconds.
pub const EXEC_JJ_TIMEOUT_SECONDS: u64 = 5;
/// Oldest `jj` that a Space supports: major, minor and patch.
pub const JJ_VERSION_MIN: (u32, u32, u32) = (0, 39, 0);
/// Oldest `jj` with which `kleya space ws attach --from` makes a checkout. An older one was not
/// tested beside a Git worktree.
pub const JJ_CHECKOUT_VERSION: (u32, u32, u32) = (0, 48, 0);
/// Oldest `jj` that reads settings in `/etc/jj`.
pub const JJ_SYSTEM_CONFIG_VERSION: (u32, u32, u32) = (0, 43, 0);
/// Oldest `jj` that knows `revsets.git-sign-on-push`, and warns of `git.sign-on-push`.
pub const JJ_SIGN_REVSET_VERSION: (u32, u32, u32) = (0, 47, 1);
/// Stale recovery ceiling on `refs/git_lock.sealed` in seconds.
pub const GIT_LOCK_TTL_SECONDS: u64 = 15;
/// Age of the last renewal at which a holder renews `refs/git_lock.sealed`, in seconds.
pub const GIT_LOCK_RENEW_SECONDS: u64 = 5;
/// Longest time from the start of a flush to its lease update, in seconds (6 h).
pub const FLUSH_COMMIT_SECONDS_MAX: u64 = 21_600;
/// Attempts to commit and confirm one flush.
pub const FLUSH_COMMIT_ATTEMPTS_MAX: u32 = 3;
/// Age at which an unreferenced object may be deleted, in seconds (24 h).
pub const GC_RETENTION_SECONDS: u64 = 86_400;
/// Lifetime of the `SpaceGrant` minted for one run of `gc` or of a `recover --ws` repair, which
/// bounds the run, in seconds (4 h).
pub const GC_GRANT_TTL_SECONDS: u64 = 14_400;
/// Limit on one operation in `shared/` that the store decides, in seconds.
pub const CLAIM_TIMEOUT_SECONDS: u64 = 10;
/// Longest `ClaimName` in bytes.
pub const CLAIM_NAME_BYTES_MAX: usize = 128;
/// Workspaces that `kleya` names in one grant. A copy of the grant is in most records of its
/// member, whose size is limited.
pub const GRANT_WORKSPACES_MAX: usize = 64;
/// Largest content of one claim in bytes.
pub const CLAIM_BYTES_MAX: usize = 4_096;
/// The same as standard base64, in characters.
pub const CLAIM_B64_MAX: usize = 5_464;
/// Largest object that is read as a claim record, in bytes (128 KiB).
pub const CLAIM_RECORD_BYTES_MAX: u64 = 131_072;
/// Claims that a daemon holds at once for one workspace.
pub const CLAIMS_PER_WORKSPACE_MAX: usize = 64;
/// Age at which garbage collection deletes a claim that no longer counts, in seconds (30 days).
pub const CLAIM_RETENTION_SECONDS: u64 = 2_592_000;
/// Age from which a claim record is replaced only under `refs/git_lock.sealed`, in seconds
/// (29 days).
pub const CLAIM_REUSE_LOCK_SECONDS: u64 = 2_505_600;
/// Interval at which a host looks in the store for claims and for what other hosts contribute, in
/// seconds.
pub const SHARED_POLL_SECONDS: u64 = 30;
/// Longest time that `kleya space ws attach --from` waits for what other hosts share, in seconds.
pub const SHARED_READ_WAIT_SECONDS: u64 = 60;
/// Packlet headers that `kleya space gc` or `kleya space recover` reads at the same time.
pub const RECOVER_READS_MAX: usize = 32;
/// Merge-and-retry attempts in one publication of shared data before backing off.
pub const SLICE_CAS_ATTEMPTS_MAX: usize = 8;
/// Maximum number of earlier roots that a `SliceRoot` names. A host uses them to find out whether a
/// publication took effect, and whether a root continues the one that it saw last.
pub const ROOT_HISTORY_MAX: usize = 64;
/// Encoded size of the files that a root snapshot of `union-cas` lists itself, from which on the
/// next publication moves them into a part of the listing, in bytes (4 MiB).
pub const LISTING_PART_BYTES: usize = 4_194_304;
/// Largest number of parts of one listing, enough for some 800,000 commits.
pub const LISTING_PARTS_MAX: usize = 1_024;
/// Largest number of files and directories that one snapshot of a shared slice lists itself.
pub const LISTED_FILES_MAX: usize = 1_000_000;
/// Directory levels in such a snapshot.
pub const SHARED_DEPTH_MAX: usize = 64;
/// Lowercase hex length of a Git object name (SHA-1).
pub const GIT_OID_HEX_LEN: usize = 40;
/// Lowercase hex length of the names that `jj` gives to operations, views and commit tables.
pub const JJ_ID_HEX_LEN: usize = 128;
/// Longest part between two slashes of a shared Git ref in bytes. Its lock, `<name>.lock`, must be
/// a valid file name.
pub const REF_COMPONENT_BYTES_MAX: usize = 250;
/// Longest full name of a shared Git ref in bytes.
pub const REF_NAME_BYTES_MAX: usize = 1_024;
/// Most that Git or `jj` may print when `kleya-spaced` asks it about a repository (256 MiB). The
/// names of the objects in a repository of six million objects fit into it.
pub const REPO_TOOL_OUTPUT_BYTES_MAX: usize = 268_435_456;
/// Largest contributed Git object that is held in memory while it is checked, in bytes (10 MiB). A
/// larger one is written piece by piece. It is fetched while other contributions are applied, and
/// so is a larger pack.
pub const CONTRIBUTED_OBJECT_MEMORY_BYTES: u64 = 10_485_760;
/// Largest file of a repository that `kleya-spaced` reads as a whole, like the index of a pack or
/// of a worktree, in bytes (256 MiB).
pub const REPO_FILE_BYTES_MAX: usize = 268_435_456;
/// Names that the status lists of what a contribution leaves out, at most.
pub const LEFT_OUT_NAMES_MAX: usize = 256;
/// Files and directories in a part of a snapshot's `linked_tree` that is read, at most.
pub const LINKED_FILES_MAX: usize = 1_000_000;
/// Directory levels in such a part.
pub const LINKED_DEPTH_MAX: usize = 64;
/// Encoded size of the files that a workspace snapshot lists itself of its contribution, from which
/// on they become a part of it, in bytes (32 KiB). Other hosts read that much with each flush. What
/// changes all the time never becomes a part, and may take more.
pub const CONTRIBUTION_TAIL_BYTES: usize = 32_768;
/// Encoded size from which on a part of a contribution is of the middle size, in bytes (512 KiB).
pub const CONTRIBUTION_PART_MIDDLE_BYTES: usize = 524_288;
/// Encoded size from which on a part of a contribution stays as it is, in bytes (2 MiB).
pub const CONTRIBUTION_PART_LARGE_BYTES: usize = 2_097_152;
/// Parts of a contribution of the small and of the middle size each, at most. One more, and all of
/// that size are put together. So their number grows slowly, and each file is stored a few times.
pub const CONTRIBUTION_PARTS_MERGE: usize = 16;
/// Size of all entries of a contribution with their paths, at most, in bytes (128 MiB). Whoever
/// reads a contribution has that much of it in memory, a few times.
pub const CONTRIBUTION_BYTES_MAX: usize = 134_217_728;
/// Largest list of a repository's refs, in the format of `packed-refs`, in bytes (64 MiB).
pub const SHARED_REFS_BYTES_MAX: usize = 67_108_864;
/// Maximum number of lost files listed by one `kleya space recover --ws`.
pub const RECOVER_LOST_FILES_MAX: usize = 10_000;
/// Maximum total length of the paths in that list, in bytes (8 MiB).
pub const RECOVER_LOST_BYTES_MAX: usize = 8_388_608;
/// Largest accepted difference between a record's timestamp and the store's time, in seconds.
pub const RECORD_TIME_SKEW_SECONDS: u64 = 300;
/// Time limit for writing one signed record, including retries, in seconds.
pub const RECORD_PUT_TIMEOUT_SECONDS: u64 = 60;
/// Maximum number of workspaces remembered in one host's `lease-marks.json`.
pub const LEASE_MARKS_MAX: usize = 4_096;
/// Largest encoded entry in `lease-marks.json` in bytes.
pub const LEASE_MARK_ENTRY_BYTES_MAX: usize = 256;
/// Largest `lease-marks.json` a host will read, in bytes (1 MiB).
pub const LEASE_MARKS_BYTES_MAX: usize = 1_048_576;
/// Maximum number of copy windows in one `SpaceManifest`.
pub const STORE_COPIES_MAX: usize = 16;
/// Epochs and keys that a host remembers for one lease it holds. Each restart that does not get
/// as far as storing a lease adds one.
pub const SIGNED_EPOCHS_MAX: usize = 32;
/// Largest `store.json` of a local store, in bytes.
pub const LOCAL_STORE_RECORD_BYTES_MAX: usize = 1_024;
/// Longest copy window in seconds (7 days).
pub const STORE_COPY_WINDOW_SECONDS_MAX: u64 = 604_800;
/// Maximum number of failing records listed in one `recover-report`.
pub const RECOVER_FAILURES_MAX: usize = 1_000;
/// Maximum total length of the object keys listed in one `recover-report`, in bytes (128 KiB).
///
/// A listing can hold keys that no Space record would use, so the count alone does not keep
/// the report below the worker's response limit.
pub const RECOVER_FAILURE_KEYS_BYTES_MAX: usize = 131_072;
/// Key generations of one Space: the number of revocations and rotations plus one.
pub const KEY_GENERATIONS_MAX: usize = 256;
/// Conflicting access records that one new record replaces.
pub const ACCESS_BRANCHES_MAX: usize = 8;
/// Objects under `access-held/` that one command looks at.
pub const ACCESS_HELD_MAX: usize = 256;
/// Members to whom one access record carries new keys.
pub const ACCESS_MEMBERS_MAX: usize = 256;
/// Revocations in one access record. A record that ends the loss of others adds several.
pub const ACCESS_REVOCATIONS_MAX: usize = 512;
/// Lost revocations that one `kleya space recover --lost-record` restates.
pub const ACCESS_REMOVED_MAX: usize = 63;
/// Unlisted key generations that one search tests, those with the oldest objects first.
pub const ACCESS_UNLISTED_MAX: usize = 1_024;
/// Leases and shared roots that one search describes, and hosts that it asks about.
pub const ACCESS_WRITINGS_MAX: usize = 4_096;
/// Maximum total length of the keys that one search lists for objects of unopened generations, in
/// bytes (512 KiB).
pub const ACCESS_UNOPENED_KEYS_BYTES_MAX: usize = 524_288;
/// Last good leases kept in one access record for repair.
pub const ACCESS_LEASES_MAX: usize = 256;
/// Largest `access.signed` that is read, in bytes (768 KiB).
pub const ACCESS_RECORD_BYTES_MAX: usize = 786_432;
/// Time between two reads of `access.signed` by an attached host, in seconds.
pub const ACCESS_POLL_SECONDS: u64 = 60;
/// Attempts to publish an access record, to attach, or to run a request with the current keys,
/// when another change comes first.
pub const ACCESS_ATTEMPTS_MAX: u32 = 3;
/// Time limit for telling hosts about a new access record, in seconds.
pub const ACCESS_NOTICE_TIMEOUT_SECONDS: u64 = 10;
/// Window during which offline cold reads return `NFS3ERR_JUKEBOX`.
pub const COLD_READ_JUKEBOX_SECONDS: u64 = 5;
/// Hard bound before an unreachable cold chunk returns `NFS3ERR_IO`.
pub const COLD_READ_TIMEOUT_SECONDS: u64 = 15;
/// Shortest wait before a cold chunk is asked for again, in milliseconds. It doubles each time.
pub const COLD_READ_BACKOFF_MIN_MS: u64 = 50;
/// Longest wait before a cold chunk is asked for again, in milliseconds.
pub const COLD_READ_BACKOFF_MAX_MS: u64 = 1_000;

/// Concurrent chunk flights per daemon.
pub const HYDRATION_INFLIGHT_CHUNKS_MAX: usize = 64;
/// Chunks of one file that one request or flush waits for at the same time. On a slow link more
/// of them would share the bandwidth until each takes longer than an attempt may, and one large
/// file would leave no flight for the others.
pub const HYDRATION_FILE_INFLIGHT_MAX: usize = 16;
/// Portion of those flights available to prefetch.
pub const HYDRATION_PREFETCH_INFLIGHT_MAX: usize = 16;
/// Chunks that wait or fly for prefetch alone. More are not queued, and are read when needed.
pub const HYDRATION_PREFETCH_QUEUED_MAX: usize = 1_024;
/// Most bytes that one request for several chunks covers (64 KiB), those between the chunks
/// included. That is an ordinary chunk, so such a request does not hold up others any longer.
pub const PACKED_READ_BYTES_MAX: usize = 65_536;
/// Most bytes between two chunks of one packlet for one request to cover both (16 KiB). A line of
/// 10 Mbit/s carries them in the time of a short round trip.
pub const PACKED_READ_GAP_BYTES_MAX: usize = 16_384;
/// Chunks that one request brings beside the one it was made for.
pub const PACKED_READ_CHUNKS_MAX: usize = 64;
/// Content of these chunks in bytes (1 MiB). They may be much larger than their frames, and are
/// held in memory until they are stored.
pub const PACKED_READ_CONTENT_BYTES_MAX: usize = 1_048_576;
/// Waiting chunks, the oldest first, that are looked at for one request.
pub const PACKED_READ_CANDIDATES_MAX: usize = 256;
/// Longest time in milliseconds for which an attempt to get a chunk from one source may bring
/// nothing, with the opening of its stream. An attempt that lasts longer in total shows that the
/// source is asked for too much at once, and a second source may be asked in any case.
pub const HYDRATION_ATTEMPT_TIMEOUT_MS: u64 = 5_000;
/// Longest time in milliseconds that such an attempt may last while bytes arrive.
pub const HYDRATION_ATTEMPT_TOTAL_MS: u64 = 30_000;
/// Maximum byte length of a `SiteLabel`.
pub const SITE_LABEL_BYTES_MAX: usize = 63;
/// Maximum rules in one `HydrationPolicy`.
pub const HYDRATION_RULES_MAX: usize = 64;
/// Concurrent attempts per hydration source, unless a rule says otherwise.
pub const HYDRATION_SOURCE_CONCURRENCY_DEFAULT: u32 = 16;
/// Largest number of concurrent attempts that a rule can allow for one source.
pub const HYDRATION_SOURCE_CONCURRENCY_MAX: u32 = 64;
/// Outcomes retained for each hydration source.
pub const HYDRATION_SAMPLES_MAX: usize = 64;
/// Outcomes that a source needs before they affect its rank.
pub const HYDRATION_SAMPLES_MIN: usize = 8;
/// Age at which an outcome is discarded, in seconds.
pub const HYDRATION_SAMPLE_TTL_SECONDS: u64 = 300;
/// The hit rate of a source counts as at least one in this many.
pub const HYDRATION_HIT_RATE_FLOOR: u32 = 64;
/// Consecutive failures after which a source ranks last in its class.
pub const HYDRATION_FAILURES_MAX: u32 = 3;
/// How long it ranks last, in seconds.
pub const HYDRATION_COOLDOWN_SECONDS: u64 = 5;
/// One in this many prefetch flights also tries out the source that has the fewest outcomes.
pub const HYDRATION_EXPLORE_INTERVAL: u64 = 16;
/// The same for a source with too few outcomes to be ranked.
pub const HYDRATION_EXPLORE_INTERVAL_UNKNOWN: u64 = 4;
/// Shortest wait for a source before another is asked as well, in milliseconds.
pub const HEDGE_DELAY_MIN_MS: u64 = 10;
/// Wait for a source without enough outcomes before another is asked as well, in milliseconds.
pub const HEDGE_DELAY_DEFAULT_MS: u64 = 100;
/// Longest wait for a source before another is asked as well, in milliseconds.
pub const HEDGE_DELAY_MAX_MS: u64 = 1_000;
/// Maximum hedged share of recent foreground flights, in percent.
pub const HEDGE_BUDGET_PERCENT: u64 = 10;
/// Number of foreground flights that count as recent.
pub const HEDGE_WINDOW_FLIGHTS: u64 = 256;
/// Hedges that are allowed however few flights there have been.
pub const HEDGE_ALLOWANCE: u64 = 8;
/// Chunks that sequential read-ahead queues at first.
pub const READAHEAD_CHUNKS_MIN: usize = 4;
/// Most chunks that sequential read-ahead queues beyond the reader.
pub const READAHEAD_CHUNKS_MAX: usize = 32;
/// Inodes with tracked sequential state.
pub const READAHEAD_FILES_MAX: usize = 1_024;
/// Interval for reading `peers/` and dialing peers without a session, in seconds.
pub const PEER_REFRESH_SECONDS: u64 = 60;
/// Concurrent packlet header reads of one discovery run.
pub const PACKLET_DISCOVERY_CONCURRENCY: usize = 64;
/// Minimum gap between two packlet listings, in milliseconds.
pub const PACKLET_DISCOVERY_INTERVAL_MS: u64 = 1_000;

/// Files with one chunk that the first cold read in a directory has fetched, and least number of
/// them in a later batch that is not the last one.
pub const PREFETCH_MAX_FILES: usize = 32;
/// Files in one batch while most of those before are read. Batches double up to this.
pub const PREFETCH_WINDOW_FILES_MAX: usize = 128;
/// Maximum total bytes of the files in one batch (1 MiB).
pub const PREFETCH_MAX_BYTES: usize = 1_048_576;
/// Entries of a directory that are looked at to choose one batch.
pub const PREFETCH_SCAN_ENTRIES_MAX: usize = 512;
/// Directories for which it is known how far their files were fetched.
pub const PREFETCH_DIRECTORIES_MAX: usize = 1_024;
/// Maximum chunk digests in one `FETCH_CHUNKS` wire request.
pub const FETCH_CHUNKS_MAX_BATCH: usize = 1_024;
/// Maximum encrypted CBOR control frame length (64 KiB).
pub const CONTROL_FRAME_BYTES_MAX: usize = 65_536;
/// Maximum plaintext `SessionPacket` size in bytes (48 KiB).
pub const SESSION_PACKET_BYTES_MAX: usize = 49_152;
/// Hard ceiling on decompressed `.spack` header CBOR bytes (4 MiB).
pub const PACKLET_HEADER_DECOMPRESSED_BYTES_MAX: usize = 4 * 1024 * 1024;
/// Hard ceiling on decompressed `.snap` bundle CBOR bytes (64 MiB).
pub const SNAPSHOT_DECOMPRESSED_BYTES_MAX: usize = 64 * 1024 * 1024;
/// Maximum allowed `AuthorIdentity` string length in bytes.
pub const AUTHOR_FIELD_BYTES_MAX: usize = 256;

/// Minimum local `NVMe` chunk cache budget in GiB.
pub const CACHE_MAX_GIB_MIN: u32 = 1;
/// Maximum local `NVMe` chunk cache budget in GiB.
pub const CACHE_MAX_GIB_MAX: u32 = 16_384;
/// Default local `NVMe` chunk cache budget in GiB.
pub const CACHE_MAX_GIB_DEFAULT: u32 = 20;
/// Share of `cache_max_gib` that eviction reduces the cache to.
pub const CACHE_LOW_WATER_PERCENT: u64 = 90;
/// Maximum age of an unpersisted access order of the cache, in seconds.
pub const CACHE_RECENCY_PERSIST_SECONDS: u64 = 10;
/// Time an unread prefetched chunk is protected from early eviction, in seconds.
pub const PREFETCH_PROTECT_SECONDS: u64 = 60;
/// Share of its volume that the cache leaves free, unless `DISK_RESERVE_BYTES_MAX` is less.
pub const DISK_RESERVE_PERCENT: u64 = 5;
/// Most free space that the cache leaves on its volume, in bytes (10 GiB).
pub const DISK_RESERVE_BYTES_MAX: u64 = 10_737_418_240;

/// Longest name of a file or directory in the mount, in bytes.
pub const FILE_NAME_BYTES_MAX: usize = 255;
/// Longest key of an artifact in bytes, which is the longest path that Linux takes.
pub const ARTIFACT_KEY_BYTES_MAX: usize = 4_096;
/// Entries of one answer with artifacts, in bytes of JSON (32 KiB).
pub const ARTIFACT_PAGE_BYTES_MAX: usize = 32_768;
/// Time in which one answer with artifacts fetches the beginning of files that may be attribute
/// files of macOS, in seconds. After that it names them.
pub const ARTIFACT_HEADS_SECONDS: u64 = 5;
/// Entries of one answer with quarantines, in bytes of JSON (32 KiB).
pub const QUARANTINE_PAGE_BYTES_MAX: usize = 32_768;
/// Refused records that one answer with quarantines names.
pub const REFUSED_QUARANTINES_MAX: usize = 16;
/// Quarantines that a status names of those that are not restored.
pub const UNRESTORED_QUARANTINES_MAX: usize = 16;
/// Files with a refused write that a daemon remembers.
pub const REFUSED_WRITES_MAX: usize = 64;
/// All paths of refused writes in one answer, in bytes of JSON (8 KiB), so that `Status` stays
/// below the size of a frame.
pub const REFUSED_WRITES_BYTES_MAX: usize = 8_192;
/// Files with a refused write that one message names. The others are counted.
pub const REFUSED_WRITES_NAMED: usize = 3;
/// Shortest time between two log lines about refused writes to the same file, in seconds.
pub const REFUSED_WRITE_LOG_SECONDS: u64 = 60;
/// Longest reason in an answer about a quarantine, in characters.
pub const QUARANTINE_REASON_CHARS_MAX: usize = 256;
/// Longest reason why a host cannot mount a Space, in characters.
pub const MOUNT_REASON_CHARS_MAX: usize = 1_024;
/// Limit on the trial whether a host can mount a Space, in seconds.
pub const COPY_PROBE_TIMEOUT_SECONDS: u64 = 5;
/// Files that the answer to a restore lists, in bytes of JSON (32 KiB).
pub const RESTORED_PATHS_BYTES_MAX: usize = 32_768;
/// Decimal digits of the largest epoch.
pub const EPOCH_DIGITS_MAX: usize = 20;
/// Age from which a file that `kleya space artifact publish` has not finished is removed, in
/// seconds since its last write (1 day).
pub const ARTIFACT_STAGED_AGE_MAX_SECONDS: u64 = 86_400;

/// Newest format of the data that hosts of a Space store for each other which this build knows.
///
/// A change raises it by one if a host without the change could lose, hide, damage or wrongly
/// publish something. "Data that hosts share" in `.specs/development-guidelines.md` has the rule.
///
/// | Format | Raised by |
/// |---|---|
/// | 1 | v0.1.0-rc.9 and before |
/// | 2 | Everything between v0.1.0-rc.9 and this record |
///
/// What a host with an older format would do with data of a newer one:
///
/// - 2: publish the work of other hosts, which is at `refs/space/` now, as its own. Leave tags and
///   remote-tracking refs of a workspace behind. Delete refs that keep commits which `jj` on
///   another host still needs. Not read a presence with `revision` and `format`.
pub const SPACE_FORMAT: u32 = 2;
/// Longest `revision` in a presence, in bytes of printable ASCII.
pub const PEER_REVISION_BYTES_MAX: usize = 64;
/// Format of a Space without a `SpaceFormat` record.
pub const SPACE_FORMAT_FIRST: u32 = 1;
/// Largest `format.signed` that is read, in bytes (16 KiB).
pub const FORMAT_RECORD_BYTES_MAX: usize = 16_384;
/// Attempts to raise the format of a Space when another change comes first.
pub const FORMAT_ATTEMPTS_MAX: u32 = 5;

/// Longest path of the signing program in an `exec-env` request, in bytes (`PATH_MAX` of Linux).
pub const SIGN_PROGRAM_BYTES_MAX: usize = 4096;

/// Longest path of the mountpoint in an `exec-env` response, in bytes (`PATH_MAX` of Linux).
pub const MOUNTPOINT_BYTES_MAX: usize = 4096;

/// Current Space local IPC protocol version.
pub const IPC_VERSION_V1: u32 = 1;

// Compile-time invariants mandated by `.specs/kleya-space/specs/01-domain-model.md`.
const _: () = assert!(INLINE_FILE_BYTES_MAX < CHUNK_MIN_BYTES);
const _: () = assert!(CHUNK_MIN_BYTES < CHUNK_AVG_BYTES);
const _: () = assert!(CHUNK_AVG_BYTES == SINGLE_CHUNK_BYTES_MAX);
const _: () = assert!(CHUNK_AVG_BYTES < CHUNK_MAX_BYTES);
const _: () = assert!(CHUNK_MAX_BYTES < PACKLET_TARGET_BYTES);
const _: () = assert!(PACKLET_TARGET_BYTES <= PACKLET_MAX_BYTES);
const _: () = assert!(COLD_READ_JUKEBOX_SECONDS < COLD_READ_TIMEOUT_SECONDS);
const _: () = assert!(COLD_READ_BACKOFF_MIN_MS < COLD_READ_BACKOFF_MAX_MS);
const _: () = assert!(COLD_READ_BACKOFF_MAX_MS < COLD_READ_JUKEBOX_SECONDS * 1_000);
const _: () = assert!(HYDRATION_PREFETCH_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX);
const _: () = assert!(HYDRATION_FILE_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX);
const _: () = assert!(HYDRATION_PREFETCH_INFLIGHT_MAX <= PREFETCH_MAX_FILES);
const _: () = assert!(PREFETCH_MAX_FILES < PREFETCH_WINDOW_FILES_MAX);
const _: () = assert!(PREFETCH_WINDOW_FILES_MAX <= PREFETCH_SCAN_ENTRIES_MAX);
const _: () = assert!(PREFETCH_WINDOW_FILES_MAX <= HYDRATION_PREFETCH_QUEUED_MAX);
const _: () = assert!(CHUNK_MAX_BYTES <= PREFETCH_MAX_BYTES);
const _: () = assert!(PACKED_READ_GAP_BYTES_MAX < PACKED_READ_BYTES_MAX);
const _: () = assert!(PACKED_READ_BYTES_MAX <= CHUNK_AVG_BYTES);
const _: () = assert!(PACKED_READ_CHUNKS_MAX <= PACKED_READ_CANDIDATES_MAX);
const _: () = assert!(CHUNK_MAX_BYTES <= PACKED_READ_CONTENT_BYTES_MAX);
const _: () = assert!(PACKED_READ_CANDIDATES_MAX <= HYDRATION_PREFETCH_QUEUED_MAX);
const _: () = assert!(HYDRATION_ATTEMPT_TIMEOUT_MS < COLD_READ_TIMEOUT_SECONDS * 1_000);
const _: () = assert!(COLD_READ_TIMEOUT_SECONDS * 1_000 < HYDRATION_ATTEMPT_TOTAL_MS);
const _: () = assert!(HYDRATION_EXPLORE_INTERVAL_UNKNOWN < HYDRATION_EXPLORE_INTERVAL);
const _: () = assert!(HYDRATION_SOURCE_CONCURRENCY_DEFAULT >= 1);
const _: () = assert!(HYDRATION_SOURCE_CONCURRENCY_DEFAULT <= HYDRATION_SOURCE_CONCURRENCY_MAX);
const _: () = assert!(HYDRATION_SOURCE_CONCURRENCY_MAX as usize <= HYDRATION_INFLIGHT_CHUNKS_MAX);
const _: () = assert!(HYDRATION_SAMPLES_MIN < HYDRATION_SAMPLES_MAX);
const _: () = assert!(HYDRATION_COOLDOWN_SECONDS < HYDRATION_SAMPLE_TTL_SECONDS);
const _: () = assert!(HEDGE_DELAY_MIN_MS < HEDGE_DELAY_DEFAULT_MS);
const _: () = assert!(HEDGE_DELAY_DEFAULT_MS < HEDGE_DELAY_MAX_MS);
const _: () = assert!(HEDGE_DELAY_MAX_MS < HYDRATION_ATTEMPT_TIMEOUT_MS);
const _: () = assert!(HEDGE_ALLOWANCE <= HEDGE_WINDOW_FLIGHTS * HEDGE_BUDGET_PERCENT / 100);
const _: () = assert!(READAHEAD_CHUNKS_MIN < READAHEAD_CHUNKS_MAX);
const _: () = assert!(READAHEAD_CHUNKS_MAX <= HYDRATION_PREFETCH_QUEUED_MAX);
// A label is never as long as an endpoint ID, so a selector is one or the other.
const _: () = assert!(SITE_LABEL_BYTES_MAX < IROH_ENDPOINT_ID_HEX_LEN);
// A flight that waits for discovery can see at least one run that began after it.
const _: () = assert!(PACKLET_DISCOVERY_INTERVAL_MS < HYDRATION_ATTEMPT_TIMEOUT_MS);
// Several checks can fail before a workspace is paused.
const _: () = assert!(3 * LEASE_HEARTBEAT_SECONDS <= LEASE_STRICT_GRACE_SECONDS);
// The check of a host that wakes past the limit is not cut short by the next one.
const _: () = assert!(COLD_READ_JUKEBOX_SECONDS < LEASE_HEARTBEAT_SECONDS);
const _: () = assert!(2 * RECORD_PUT_TIMEOUT_SECONDS < RECORD_TIME_SKEW_SECONDS);
// `kleya` still waits when the worker has read back what it did not see stored.
const _: () = assert!(INIT_UPLOAD_SECONDS + INIT_READ_BACK_SECONDS < INIT_WORKER_SECONDS);
const _: () = assert!(INIT_UPLOAD_SECONDS <= RECORD_PUT_TIMEOUT_SECONDS);
const _: () = assert!(RECORD_TIME_SKEW_SECONDS < STORE_COPY_WINDOW_SECONDS_MAX);
// Two renewals can fail before the lock may be taken by someone else.
const _: () = assert!(3 * GIT_LOCK_RENEW_SECONDS <= GIT_LOCK_TTL_SECONDS);
// What a flush has uploaded is still recent long after its lease names it.
const _: () = assert!(4 * FLUSH_COMMIT_SECONDS_MAX <= GC_RETENTION_SECONDS);
// An operation that replaces an old claim ends before its lock does.
const _: () = assert!(CLAIM_TIMEOUT_SECONDS < GIT_LOCK_TTL_SECONDS);
// Whoever finds a claim too young for the lock has replaced it long before it may be deleted.
const _: () = assert!(CLAIM_REUSE_LOCK_SECONDS + GC_RETENTION_SECONDS <= CLAIM_RETENTION_SECONDS);
const _: () = assert!(CLAIM_TIMEOUT_SECONDS < SHARED_POLL_SECONDS);
// One look that fails does not end the wait.
const _: () = assert!(SHARED_READ_WAIT_SECONDS >= 2 * SHARED_POLL_SECONDS);
// One look at the bucket that fails or takes long is not yet a problem in `kleya status`.
const _: () = assert!(
    kleya_core::limits::STATUS_BUCKET_SILENT_SECONDS
        >= 4 * (SHARED_POLL_SECONDS + CLAIM_TIMEOUT_SECONDS)
);
const _: () = assert!(CLAIM_B64_MAX == CLAIM_BYTES_MAX.div_ceil(3) * 4);
const _: () = assert!(
    8 * ((GRANT_WORKSPACES_MAX * WORKSPACE_NAME_BYTES_MAX) as u64) < CLAIM_RECORD_BYTES_MAX
);
// Next to the content there are a grant and signatures.
const _: () = assert!(2 * (CLAIM_B64_MAX as u64) < CLAIM_RECORD_BYTES_MAX);
const _: () = assert!(FILE_NAME_BYTES_MAX < ARTIFACT_KEY_BYTES_MAX);
const _: () = assert!(0 < REFUSED_WRITES_NAMED && REFUSED_WRITES_NAMED < REFUSED_WRITES_MAX);
// The longest key fits on a page even if JSON needs six bytes for each of its own, and a page fits
// into a frame that a Node forwards as Base64.
const _: () = assert!(6 * ARTIFACT_KEY_BYTES_MAX + 1_024 <= ARTIFACT_PAGE_BYTES_MAX);
const _: () = assert!((ARTIFACT_PAGE_BYTES_MAX + 1_024).div_ceil(3) * 4 < CONTROL_FRAME_BYTES_MAX);
// An answer with quarantines also names refused records, whose reasons may need six bytes of JSON
// for each byte, and four bytes for each character.
const REFUSED_QUARANTINE_BYTES_MAX: usize = 6 * QUARANTINE_REASON_CHARS_MAX + 256;
const _: () = assert!(
    QUARANTINE_PAGE_BYTES_MAX + REFUSED_QUARANTINES_MAX * REFUSED_QUARANTINE_BYTES_MAX + 1_024
        < CONTROL_FRAME_BYTES_MAX
);
const _: () = assert!(RESTORED_PATHS_BYTES_MAX + 8_192 < CONTROL_FRAME_BYTES_MAX);
const _: () = assert!(u64::MAX.ilog10() as usize + 1 == EPOCH_DIGITS_MAX);
const _: () = assert!(LEASE_MARKS_MAX * LEASE_MARK_ENTRY_BYTES_MAX <= LEASE_MARKS_BYTES_MAX);
const _: () = assert!(LOCAL_EXTENT_BYTES == SINGLE_CHUNK_BYTES_MAX);
const _: () = assert!(FILE_BYTES_MAX.is_multiple_of(LOCAL_EXTENT_BYTES as u64));
const _: () = assert!(MODE_MASK & 0o6000 == 0);
const _: () = assert!(PACKLET_PREFIX_BYTES == 4 + 4 + AEAD_SALT_BYTES + KEY_ID_BYTES);
// A host that polls notices a change before a record it could have signed meanwhile is too old.
const _: () = assert!(ACCESS_POLL_SECONDS < RECORD_TIME_SKEW_SECONDS);
const _: () = assert!(ACCESS_BRANCHES_MAX < KEY_GENERATIONS_MAX);
const _: () = assert!(SPACE_FORMAT > SPACE_FORMAT_FIRST);
// The store may cut off a longer object after `ACCESS_RECORD_BYTES_MAX`.
const _: () = assert!(FORMAT_RECORD_BYTES_MAX < ACCESS_RECORD_BYTES_MAX);
// Each generation can have its entry, and there is room for several recoveries.
const _: () = assert!(KEY_GENERATIONS_MAX + 4 * (ACCESS_REMOVED_MAX + 1) <= ACCESS_REVOCATIONS_MAX);
const _: () = assert!(REF_COMPONENT_BYTES_MAX + ".lock".len() == FILE_NAME_BYTES_MAX);
const _: () = assert!(REF_COMPONENT_BYTES_MAX < REF_NAME_BYTES_MAX);
const _: () = assert!(SLICE_CAS_ATTEMPTS_MAX < ROOT_HISTORY_MAX);
const _: () = assert!(4 * LISTING_PART_BYTES <= SNAPSHOT_DECOMPRESSED_BYTES_MAX);
const _: () = assert!(CONTRIBUTION_TAIL_BYTES < CONTRIBUTION_PART_MIDDLE_BYTES);
const _: () = assert!(CONTRIBUTION_PART_MIDDLE_BYTES < CONTRIBUTION_PART_LARGE_BYTES);
const _: () = assert!(2 * CONTRIBUTION_PART_LARGE_BYTES <= LISTING_PART_BYTES);
// Merging the small ones gives a part of the next size.
const _: () =
    assert!(CONTRIBUTION_PARTS_MERGE * CONTRIBUTION_TAIL_BYTES >= CONTRIBUTION_PART_MIDDLE_BYTES);
// Those of `repo/` and of `artifacts/` count apart, and any two full ones take a full size.
const _: () = assert!(
    4 * CONTRIBUTION_PARTS_MERGE + 2 * (CONTRIBUTION_BYTES_MAX / CONTRIBUTION_PART_LARGE_BYTES + 1)
        <= LISTING_PARTS_MAX
);
const _: () = assert!(LISTING_PART_BYTES < CONTRIBUTION_BYTES_MAX);
const _: () = assert!(GIT_OID_HEX_LEN == 2 * 20 && JJ_ID_HEX_LEN == 2 * 64);
// A few objects with invented generations do not hide the real ones.
const _: () = assert!(4 * KEY_GENERATIONS_MAX <= ACCESS_UNLISTED_MAX);
const _: () = assert!(ML_DSA_65_PUB_BYTES == 1_952 && ML_DSA_65_SIG_BYTES == 3_309);
const _: () = assert!(ED25519_PUB_BYTES == 32 && ED25519_SIG_BYTES == 64);
const _: () = assert!(
    ML_KEM_768_EK_BYTES == 1_184 && ML_KEM_768_CT_BYTES == 1_088 && ML_KEM_768_SS_BYTES == 32
);
const _: () = assert!(CACHE_MAX_GIB_MIN <= CACHE_MAX_GIB_DEFAULT);
const _: () = assert!(CACHE_MAX_GIB_DEFAULT <= CACHE_MAX_GIB_MAX);
const _: () = assert!(CACHE_LOW_WATER_PERCENT < 100);
const _: () = assert!(DISK_RESERVE_PERCENT < 100);
// A crash loses the records of chunks that are still protected, not of older ones.
const _: () = assert!(CACHE_RECENCY_PERSIST_SECONDS < PREFETCH_PROTECT_SECONDS);
const _: () = assert!(INLINE_FILE_B64_MAX == 1_368);
const _: () = assert!(SNAPSHOT_DEBOUNCE_MS < FLUSH_INTERVAL_MIN_SECONDS * 1_000);
const _: () = assert!(COPY_PASS_GAP_MIN_SECONDS < COPY_PASS_GAP_MAX_SECONDS);
const _: () = assert!(COPY_PASS_GAP_MAX_SECONDS <= FLUSH_DELAY_MAX_SECONDS);
const _: () = assert!(COPY_PASS_GAP_FACTOR > 0 && COPY_READ_ATTEMPTS_MAX > 0);
const _: () = assert!(COPY_FILES_MAX > 0 && COPY_FETCHES_MAX <= HYDRATION_PREFETCH_QUEUED_MAX);
const _: () = assert!(COPY_KEPT_ASIDE_MAX > 0);
const _: () = assert!(COPY_RECORD_BYTES_MAX > 6 * MOUNTPOINT_BYTES_MAX as u64);
const _: () = assert!(COPY_FETCH_RETRY_MS > 0 && COPY_FETCH_RETRY_MS <= 1_000);
const _: () = assert!(COPY_CLOCK_WAIT_MS < COPY_PASS_GAP_MIN_SECONDS * 1_000);
const _: () = assert!(COPY_LAST_PASS_TIMEOUT_SECONDS < COPY_FLUSH_PASS_TIMEOUT_SECONDS);
const _: () =
    assert!(COPY_LAST_PASS_TIMEOUT_SECONDS <= kleya_core::limits::SPACE_STOP_TIMEOUT_SECONDS / 2);
// `kleyad` forwards the answer that names them.
const _: () = assert!(COPY_PROBLEMS_BYTES_MAX < kleya_core::remote::FRAME_MAX / 4);
const _: () = assert!(FLUSH_INTERVAL_MIN_SECONDS < FLUSH_DELAY_MAX_SECONDS);
const _: () = assert!(FLUSH_DELAY_MAX_SECONDS < FLUSH_INTERVAL_MAX_SECONDS);
const _: () = assert!(FLUSH_INTERVAL_MAX_SECONDS < FLUSH_COMMIT_SECONDS_MAX);
const _: () = assert!(SHARED_REFS_BYTES_MAX <= REPO_FILE_BYTES_MAX);
const _: () = assert!(CONTRIBUTED_OBJECT_MEMORY_BYTES >= LOCAL_EXTENT_BYTES as u64);
const _: () = assert!(FLUSH_RETRY_MAX_SECONDS < FLUSH_INTERVAL_MAX_SECONDS);
const _: () = assert!(PACKLET_HEADER_DECOMPRESSED_BYTES_MAX < PACKLET_MAX_BYTES);
const _: () = assert!(PACKLET_HEADER_DECOMPRESSED_BYTES_MAX < SNAPSHOT_DECOMPRESSED_BYTES_MAX);

/// Longest path of a directory for host files, in bytes. The system takes no longer one.
pub const HOST_FILES_PATH_BYTES_MAX: usize = 4_096;
/// Longest reason why host files cannot be used, in characters.
pub const HOST_FILES_ERROR_CHARS_MAX: usize = 256;
/// Time in which `status` adds up the sizes of host files, in milliseconds. After that it shows
/// what it has as a lower bound.
pub const HOST_FILES_COUNT_TIMEOUT_MS: u64 = 2_000;

/// Settings files of projects that `kleya space exec` reads for one tool. With more, it leaves the
/// tool alone.
pub const HOST_FILES_PROJECT_FILES_MAX: usize = 256;
/// Largest settings file that it reads, in bytes.
pub const HOST_FILES_SETTINGS_BYTES_MAX: usize = 1_048_576;
/// Longest time that it looks for settings, in milliseconds. On a new Node the files can have to
/// come from the bucket first.
pub const HOST_FILES_LOOK_TIMEOUT_MS: u64 = 10_000;

/// Longest wait for an answer to a request to move the local store, in seconds.
pub const STORE_MOVE_ANSWER_SECONDS: u64 = 1;
/// Time between two lines of progress of such a move, in seconds.
pub const STORE_MOVE_PROGRESS_SECONDS: u64 = 5;
/// Time without an open request after which such a move is cancelled, in seconds.
pub const STORE_MOVE_ABANDONED_SECONDS: u64 = 10;
// A client that repeats its request at once never lets a move be given up.
const _: () = assert!(STORE_MOVE_ABANDONED_SECONDS > 2 * STORE_MOVE_ANSWER_SECONDS);
const _: () = assert!(STORE_MOVE_PROGRESS_SECONDS > STORE_MOVE_ANSWER_SECONDS);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_length_constants_match_standard_padded_encoding() {
        let b64_len = |n: usize| n.div_ceil(3) * 4;
        assert_eq!(b64_len(ML_DSA_65_PUB_BYTES), ML_DSA_65_PUB_B64_LEN);
        assert_eq!(b64_len(ED25519_PUB_BYTES), ED25519_PUB_B64_LEN);
        assert_eq!(b64_len(ML_DSA_65_SIG_BYTES), ML_DSA_65_SIG_B64_LEN);
        assert_eq!(b64_len(ED25519_SIG_BYTES), ED25519_SIG_B64_LEN);
        assert_eq!(b64_len(ML_KEM_768_EK_BYTES), ML_KEM_768_EK_B64_LEN);
        assert_eq!(b64_len(ML_KEM_768_CT_BYTES), ML_KEM_768_CT_B64_LEN);
        assert_eq!(b64_len(INLINE_FILE_BYTES_MAX), INLINE_FILE_B64_MAX);
        assert_eq!(b64_len(CLAIM_BYTES_MAX), CLAIM_B64_MAX);
    }

    #[test]
    fn lock_renewal_and_flush_time_leave_their_margins() {
        let renewals = GIT_LOCK_TTL_SECONDS / GIT_LOCK_RENEW_SECONDS;
        assert!(renewals >= 3, "{renewals}");
        let flushes = GC_RETENTION_SECONDS / FLUSH_COMMIT_SECONDS_MAX;
        assert!(flushes >= 4, "{flushes}");
        // The documentation promises 17 hours for a host that is fenced late.
        let margin = GC_RETENTION_SECONDS - FLUSH_COMMIT_SECONDS_MAX - RECORD_TIME_SKEW_SECONDS;
        assert!(margin > 17 * 3_600, "{margin}");
    }

    #[test]
    fn manifest_copy_windows_are_bounded_in_number_and_length() {
        use crate::model::{records::validate_store_copies, StoreCopyWindow};
        let window = |span: u64| StoreCopyWindow {
            copied_after: 1_000,
            copied_before: 1_000 + span,
        };
        for (count, accepted) in [(15, true), (16, true), (17, false)] {
            let windows = vec![window(1); count];
            assert_eq!(validate_store_copies(&windows).is_ok(), accepted, "{count}");
        }
        for (span, accepted) in [(604_799, true), (604_800, true), (604_801, false)] {
            assert_eq!(window(span).validate().is_ok(), accepted, "{span}");
        }
        let reversed = StoreCopyWindow {
            copied_after: 2,
            copied_before: 1,
        };
        assert!(reversed.validate().is_err());
    }
}
