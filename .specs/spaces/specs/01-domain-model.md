# 01 — Domain Model

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../01-domain-model.md`](../../01-domain-model.md) and [`canonical-types.schema.json`](canonical-types.schema.json).

`space-core::model` defines validated identifiers, slice descriptors, cryptographic grants, Merkle metadata nodes, and lease records. Constructors validate all bounds at parse time.

---

## Identifiers and named limits

| Newtype / Constant | Rule / Value | Purpose |
|---|---|---|
| `SpaceName` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes) | Local handle and mount directory name |
| `WorkspaceName` | `^[a-z0-9][a-z0-9_-]{0,62}$` (max 63 bytes, excludes `repo`, `artifacts`, `shared`) | Handle under `ws/<name>` |
| `SiteLabel` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes, excludes `s3`) | Network location of a Space member, used only for hydration rules |
| `HydrationStrategy` | `adaptive` \| `prefer` \| `fallback` \| `never` | How a reader uses a hydration source |
| `SpaceId` | 64 lowercase hex chars (`BLAKE3` of canonical root `HybridSigningPublicKey`) | Algorithm-agile cryptographic identity of a Space |
| `HybridSigningPublicKey` | `mldsa65-ed25519` (`1_952`-byte `ML-DSA-65` + `32`-byte `Ed25519`, base64) | Composite root or member verifying key bundle |
| `HybridSignature` | `mldsa65-ed25519` (`3_309`-byte `ML-DSA-65` + `64`-byte `Ed25519`, base64) | Composite post-quantum + classical signature; both halves must verify |
| `SliceKind` | `union-cas` \| `coord` \| `leased-workspace` \| `local-scratch` | Consistency slice discriminator |
| `LeaseMode` | `optimistic` \| `strict` | Offline continuation vs grace-window halt policy |
| `ClaimName` | `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$` (max `CLAIM_NAME_BYTES_MAX`, 128 bytes) | File name in `shared/claims/` |
| `VcsMode` | `jj` \| `git` \| `both` | Enabled version-control workspace integrations |
| `INLINE_FILE_BYTES_MAX` | `1_024` | Files at or below 1 KiB ride inline in `InodeEntry` |
| `SINGLE_CHUNK_BYTES_MAX` | `65_536` | Files at or below 64 KiB store one `Blake3Digest` without FastCDC |
| `CHUNK_MIN_BYTES` / `AVG` / `MAX` | `16_384` / `65_536` / `262_144` | FastCDC Gear-hash cut bounds. The average is a target: the cut masks have 18 bits below it and 13 above it |
| `LOCAL_EXTENT_BYTES` | `65_536` | Fixed plaintext slice size per AEAD-sealed extent block in the local workspace upper store |
| `PACKLET_TARGET_BYTES` / `MAX` | `8_388_608` / `16_777_216` | Bundled `.spack` size threshold and hard ceiling |
| `SNAPSHOT_DEBOUNCE_MS` | `350` | Time without an edit after which a workspace is flushed |
| `FLUSH_INTERVAL_MIN_SECONDS` | `10` | Shortest time between the beginnings of two background flushes of a workspace |
| `FLUSH_SNAPSHOT_GAP_FACTOR` | `4` | That time as a multiple of what uploading the `.snap` objects of the last flush took |
| `FLUSH_INTERVAL_MAX_SECONDS` | `300` | Most that this upload time delays the next background flush |
| `FLUSH_DELAY_MAX_SECONDS` | `30` | Age of the oldest unflushed edit at which a workspace that is never quiet is flushed |
| `FLUSH_RETRY_MAX_SECONDS` | `60` | Longest wait before a failed background flush is repeated |
| `BACKGROUND_FLUSHES_MAX` | `4` | Workspaces that one daemon flushes in the background at the same time (`space-daemon`) |
| `LEASE_UPDATE_TIMEOUT` | `15 s` | Limit on the requests of a flush during which the state of the daemon is locked (`space-daemon`) |
| `FLUSH_STOP_TIMEOUT` | `10 s` | Wait for flushes that were told to stop (`space-daemon`) |
| `RECLAIM_QUIET_SECONDS` | `600` | Time since the last change of a flushed file after which its local extents are given up |
| `RECLAIM_POLL_INTERVAL` | `30 s` | Time between two looks for such files (`space-daemon`) |
| `FLUSHED_BATCH_FILES` | `256` | Files whose stored content is noted in one transaction after a flush |
| `RECLAIM_BATCH_FILES` | `64` | Files whose local extents one transaction gives up |
| `RECLAIM_SCAN_FILES_MAX` | `4_096` | Flushed files that are looked at to make space for one change on a full volume |
| `LEASE_HEARTBEAT_SECONDS` | `20` | Interval at which a holder checks each of its stored leases, and limit on one check |
| `LEASE_STRICT_GRACE_SECONDS` | `120` | Longest time without a successful lease check before a `strict` workspace is paused |
| `LEASE_LAST_CHECK_ATTEMPT` | `2 s` | Limit on one attempt of the check that a `strict` workspace gets at its limit (`space-daemon`) |
| `LEASE_LAST_CHECK_PAUSE` | `500 ms` | Pause between two such attempts (`space-daemon`) |
| `LEASE_WATCH_INTERVAL` | `1 s` | Interval at which the daemon looks which checks are due (`space-daemon`) |
| `INIT_WORKER_SECONDS` | `60` | Longest time that `kleya space init` waits for each of its two worker requests |
| `INIT_UPLOAD_SECONDS` | `30` | Longest time that the worker spends on storing the manifest of a new Space |
| `INIT_READ_BACK_SECONDS` | `15` | Longest time that it then reads what is there, if the upload was not confirmed |
| `INIT_RECORDS_READ_MAX` | `8` | Records under each of `roots/`, `leases/` and `peers/` that `init` opens to find out whether a prefix without a manifest is of its Space |
| `EXEC_LEASE_POLL_SECONDS` | `2` | Interval at which `kleya space exec` checks its workspace |
| `EXEC_STUCK_LOOK_SECONDS` | `10` | Interval at which it looks for a [build that waits for itself](09-host-files.md#a-build-that-waits-for-itself) |
| `REVISION_ASKED_SECONDS` | `2` | Limit on asking `kleyad` for the build of a `kleya-spaced` after a [failed request](06-ipc-and-daemon.md#kleya-space-command-mapping) (`kleya-cli`) |
| `EXEC_STOP_GRACE_SECONDS` | `10` | Time between `SIGTERM` and `SIGKILL` for the child of a paused or fenced workspace |
| `EXEC_JJ_TIMEOUT_SECONDS` | `5` | Longest wait of `kleya space exec` for an answer of `jj` about its version or paths |
| `CONTRIBUTION_PASS_GAP` | `1 s` | Least time between two such looks, however many peers announce one (`space-daemon`) |
| `ANNOUNCEMENT_GAP` | `1 s` | Least time between two looks that announcements of peers start (`space-daemon`) |
| `ANNOUNCE_TIMEOUT` | `5 s` | Limit on telling all peers about something new. The session of a peer that has not taken it by then ends (`space-daemon`) |
| `LAST_ANNOUNCEMENTS_TIMEOUT` | `2 s` | Limit on the announcements that a teardown still sends (`space-daemon`) |
| `ANNOUNCED_REMOVALS_MAX` | `256` | Most replaced operation heads that one `AnnounceOpHeads` names (`space-daemon`) |
| `CONTRIBUTION_RETRY_MAX` | `600 s` | Longest wait before a contribution that could not be applied is tried again (`space-daemon`) |
| `CONTRIBUTION_TOOL_TIMEOUT` | `60 s` | Limit on all Git and `jj` commands that a snapshot waits for together (`space-daemon`) |
| `REPO_TOOL_TIMEOUT` | `600 s` | Limit on one Git command that checks or adds objects (`space-daemon`) |
| `ATTACH_RESTORE_WAIT` | `8 s` | How long `ws attach` waits for the branch, index and operations of the last holder (`space-daemon`) |
| `TEARDOWN_PUBLISH_TIMEOUT` | `10 s` | Limit on storing contributions before the operating system unmounts (`space-daemon`) |
| `JJ_VERSION_MIN` | `0.39.0` | Oldest `jj` whose bookmarks are contributed, and that signs commits |
| `JJ_SYSTEM_CONFIG_VERSION` | `0.43.0` | Oldest `jj` that reads settings in `/etc/jj` |
| `JJ_SIGN_REVSET_VERSION` | `0.47.1` | Oldest `jj` that knows `revsets.git-sign-on-push` |
| `CONNECTIVITY_CHECKS_MAX` | `1_024` | Commands that look for the contributed branches with missing commits, by halving, and again as many for the refs that only go to the next holder. Those that are not decided by then count as incomplete (`space-daemon`) |
| `ANCESTRY_QUESTIONS_AT_ONCE` | `8` | Git processes that say at the same time which of two commits contains the other, when a workspace is taken over (`space-daemon`) |
| `PACK_BEGIN_BYTES_MIN` | `64` | Bytes at the beginning of an unfinished Git pack that have to be the same as those of a contributed one before it is deleted (`space-nfs`) |
| `JJ_HEADS_MAX` | `16` | Concurrent `jj` operations that a snapshot can contribute (`space-daemon`) |
| `CONTRIBUTED_OBJECT_MEMORY_BYTES` | `10_485_760` | Largest contributed Git object that is checked in memory. A larger one, or a larger pack, is downloaded while other contributions are applied (10 MiB) |
| `REPO_TOOL_OUTPUT_BYTES_MAX` | `268_435_456` | Most that Git or `jj` may print when the daemon asks it something (256 MiB) |
| `REPO_FILE_BYTES_MAX` | `268_435_456` | Largest repository file that is read as a whole, such as the index of a pack (256 MiB) |
| `SHARED_REFS_BYTES_MAX` | `67_108_864` | Largest list of refs in a contribution or in `coord` (64 MiB) |
| `LINKED_FILES_MAX` / `LINKED_DEPTH_MAX` | `1_000_000` / `64` | Files and directories, and directory levels, below one directory of a contribution that is read |
| `CONTRIBUTION_TAIL_BYTES` | `32_768` | Size of the entries for files of a contribution that rarely change, from which on they move out of the snapshot into a part (32 KiB) |
| `CONTRIBUTION_PART_MIDDLE_BYTES` / `CONTRIBUTION_PART_LARGE_BYTES` | `524_288` / `2_097_152` | Sizes from which on a part of a contribution is of the middle size (512 KiB), and is never put together with others (2 MiB) |
| `CONTRIBUTION_PARTS_MERGE` | `16` | Parts of the small and of the middle size each that a contribution has for `repo/` and for `artifacts/`, at most |
| `CONTRIBUTION_BYTES_MAX` | `134_217_728` | Size of the entries of one contribution with their paths, at most, for writers and readers (128 MiB) |
| `SNAPSHOT_PARTS_AT_ONCE` | `8` | Parts of a snapshot that a host stores or reads at the same time (`space-daemon`) |
| `SNAPSHOT_PEER_WAIT` / `SNAPSHOT_PEER_REST` | `5 s` / `60 s` | How long peers alone are asked for an object of a snapshot before the bucket is asked as well, and how long a peer is then left out that the bucket was faster than (`space-daemon`) |
| `LEFT_OUT_NAMES_MAX` | `256` | Names in each list of the publication status |
| `REF_NAME_BYTES_MAX` / `REF_COMPONENT_BYTES_MAX` | `1_024` / `250` | Longest Git ref that is contributed, and longest part of it between two slashes |
| `GIT_LOCK_TTL_SECONDS` | `15` | Stale recovery ceiling on `refs/git_lock.sealed` |
| `GIT_LOCK_RENEW_SECONDS` | `5` | Age of the last renewal at which a lock holder renews `refs/git_lock.sealed` |
| `CLAIM_TIMEOUT_SECONDS` | `10` | Limit on one change in `shared/claims/`, and on one creation, link, rename or removal in the rest of `shared/` |
| `CLAIM_BYTES_MAX` / `CLAIM_B64_MAX` | `4_096` / `5_464` | Content of one claim, in bytes and as base64 |
| `CLAIM_RECORD_BYTES_MAX` | `131_072` | Largest object that is read as a claim record (128 KiB) |
| `GRANT_WORKSPACES_MAX` | `64` | Workspaces that `kleya` names in one `SpaceGrant` |
| `CLAIMS_PER_WORKSPACE_MAX` | `64` | Claims that a daemon holds at once for one workspace |
| `CLAIM_RETENTION_SECONDS` | `2_592_000` | Age (30 days) at which garbage collection deletes a claim that no longer counts |
| `CLAIM_REUSE_LOCK_SECONDS` | `2_505_600` | Age (29 days) from which replacing a claim record needs the Git lock |
| `SHARED_POLL_SECONDS` | `30` | Interval at which a host looks for changes of other hosts: claims, contributions and the shared slices |
| `SHARED_READ_WAIT_SECONDS` | `60` | How long [`ws attach --from`](06-ipc-and-daemon.md#kleya-space-command-mapping) waits until the shared data was read for the first time, at least two intervals of `SHARED_POLL_SECONDS` |
| `JJ_CHECKOUT_VERSION` | `0.48.0` | The oldest `jj` with which `ws attach --from` makes a checkout |
| `SLICE_CAS_ATTEMPTS_MAX` | `8` | Attempts of one publication to replace the root of a shared slice before it fails and is repeated later |
| `ROOT_HISTORY_MAX` | `64` | Earlier snapshots that a `SliceRoot` names |
| `LISTING_PART_BYTES` | `4_194_304` | Size of the entries for `repo/` in a `union-cas` snapshot from which on they move into parts, and largest size of a part (4 MiB) |
| `LISTING_PARTS_MAX` | `1_024` | Parts of one `union-cas` snapshot, or of the contribution in one workspace snapshot |
| `LISTED_FILES_MAX` / `SHARED_DEPTH_MAX` | `1_000_000` / `64` | Files and directories, and directory levels, that one snapshot of a shared slice lists itself |
| `SHARED_PASS_GAP` | `1 s` | Least time between two passes over the shared slices (`space-daemon`) |
| `SHARED_FIRST_TIMEOUT` | `10 s` | Time for which the flush of a workspace, and the copying in of a repository, wait for the shared data (`space-daemon`) |
| `NAME_CALLS_MAX` / `NAME_CALLS_UNTOLD_MAX` | `128` / `64` | Changes of names in `shared/` under way at once, and answers kept whose client has gone (`space-daemon`) |
| `CLAIM_RETRY_PAUSE` | `200 ms` | Pause before a change of a claim is tried again (`space-daemon`) |
| `CLAIM_REPEAT_LIMIT` | `120 s` | Time for which a claim, or the answer to a change of names in `shared/`, is kept whose client left before it got the answer (`space-daemon`) |
| `CLAIM_RECORDS_MAX` / `CLAIMS_SHOWN_MAX` | `16_384` / `2_048` | Claim records that a host keeps in view, and claims that `shared/claims/` shows (`space-daemon`) |
| `FILE_NAME_BYTES_MAX` | `255` | Longest name of a file or directory in the mount |
| `ARTIFACT_KEY_BYTES_MAX` | `4_096` | Longest key of an artifact, its path below `artifacts/` |
| `ARTIFACT_PAGE_BYTES_MAX` | `32_768` | Keys in one answer to `list-artifacts`, as the answer encodes them (32 KiB) |
| `ARTIFACT_HEADS_SECONDS` | `5` | Time in which one of these answers fetches the beginning of files that may hold attributes of macOS |
| `QUARANTINE_PAGE_BYTES_MAX` | `32_768` | Entries in one answer to `list-quarantines`, as the answer encodes them (32 KiB) |
| `REFUSED_QUARANTINES_MAX` | `16` | Refused records that the last of these answers names. It counts all |
| `UNRESTORED_QUARANTINES_MAX` | `16` | Quarantines of the host that are not restored and that a status names. It counts all |
| `QUARANTINE_REASON_CHARS_MAX` | `256` | Characters of a reason in an answer about quarantines |
| `REFUSED_WRITES_MAX` | `64` | Files with a refused write that a daemon remembers (`space-core`) |
| `REFUSED_WRITES_BYTES_MAX` | `8_192` | Length of all paths of refused writes in one answer, as JSON writes them. Those that do not fit are counted, so that `Status` stays below the size of a frame |
| `REFUSED_WRITES_NAMED` | `3` | Files that one message names; the others are counted |
| `REFUSED_WRITE_LOG_SECONDS` | `60` | Shortest time between two log lines about refused writes to the same file |
| `COPY_PROBE_TIMEOUT_SECONDS` | `5` | Trial whether the host can mount |
| `MOUNT_REASON_CHARS_MAX` | `1_024` | Characters of the reason in `MountSupport` |
| `COPY_FILES_MAX` | `1_000_000` | Names that are copied in for one attach, Git objects included |
| `COPY_FETCHES_MAX` | `64` | Chunks that are asked for ahead while copying in |
| `COPY_FETCH_RETRY_MS` | `1_000` | Pause before a chunk that the bucket has not given is asked for again while copying in |
| `COPY_CLOCK_WAIT_MS` | `1_000` | Longest wait, at a write-back, for the clock of the file system to pass the times of the files |
| `COPY_PASS_GAP_MIN_SECONDS` | `2` | Shortest time between two passes |
| `COPY_PASS_GAP_FACTOR` | `10` | That time as a multiple of the last pass, and between two readings of one file |
| `COPY_PASS_GAP_MAX_SECONDS` | `30` | Longest time between two passes |
| `COPY_SETTLE_SECONDS` | `60` | Shortest time between two write-backs in the background |
| `COPY_READ_ATTEMPTS_MAX` | `3` | Readings of a file, or of the Git state, that changes, in one pass |
| `COPY_UNSTEADY_SECONDS` | `60` | Time after which a file that never keeps still is stored as it was read |
| `COPY_FLUSH_PASS_TIMEOUT_SECONDS` | `600` | Pass of `ws flush`, `ws release` and a plain `unmount` |
| `COPY_LAST_PASS_TIMEOUT_SECONDS` | `45` | Both last passes together after a stop signal, at the end of a grant, and with `--force` or `--discard` |
| `COPY_PROBLEMS_MAX` / `COPY_PROBLEMS_BYTES_MAX` | `64` / `8_192` | Files that `Status` names, and the length of their paths together. It counts all, and names those whose content would be lost before others |
| `COPY_ERROR_CHARS_MAX` | `1_024` | Characters of the last error in the status of a copy |
| `COPY_RECORD_BYTES_MAX` | `32_768` | Largest `copy.json` that is read |
| `COPY_KEPT_ASIDE_MAX` | `10_000` | Names `kept-<n>` for files and trees that stay in `.kleya/ended/` and cannot keep their path |
| `RESTORED_PATHS_BYTES_MAX` | `32_768` | Files that the answer to `restore-quarantine` names, as it encodes them (32 KiB). It counts all |
| `RESTORE_FETCHES_MAX` / `RESTORE_CHUNKS_AHEAD` | `8` / `64` | Files that a restore copies at the same time, and chunks that all of them together ask for ahead (`space-daemon`) |
| `RESTORE_ATTEMPTS_MAX` | `5` | How often a restore looks again at files that programs change meanwhile (`space-daemon`) |
| `REPLACED_KEPT_SECONDS` | `600` | How long programs can still write to a file that a restore has replaced (`space-nfs`) |
| `CONFLICT_NAMES_MAX` | `1_024` | Conflict names that are tried for one file (`space-nfs`) |
| `TX_LISTINGS_MAX` | `256` | Directories that one transaction of the local store keeps decoded (`space-nfs`) |
| `QUARANTINE_LOST_NAMED_MAX` | `5` | Branches and artifacts that the refusal to delete a quarantine names (`space-daemon`) |
| `QUARANTINE_REFS_ATTEMPTS_MAX` / `QUARANTINE_REFS_PAUSE` | `20` / `100 ms` | How often the deletion of a quarantine waits for a Git command that has locked the refs, and for how long (`space-daemon`) |
| `ARTIFACT_STAGED_AGE_MAX_SECONDS` | `86_400` | Time since its last write after which the unfinished file of an `artifact publish` that no longer runs may be deleted (24 h) |
| `ARTIFACT_UNSTORED_BYTES_MAX` | `4_194_304` | Bytes of an artifact that `publish` or `get` writes before it has them stored, so that Ctrl-C does not wait for more (`kleya-core`, 4 MiB) |
| `ARTIFACT_INTERRUPT_SECONDS_MAX` | `20` | Time that an interrupted `publish` or `get` has to remove its file before the command ends without that (`kleya-core`) |
| `FLUSH_COMMIT_SECONDS_MAX` | `21_600` | Maximum time from the start of a flush to its lease update (6 h) |
| `FLUSH_COMMIT_ATTEMPTS_MAX` | `3` | Attempts to commit and confirm one flush |
| `GC_RETENTION_SECONDS` | `86_400` | Age at which an unreferenced object may be deleted (24 h) |
| `GC_GRANT_TTL_SECONDS` | `14_400` | Lifetime of the `SpaceGrant` minted for one run of `gc` or of a `recover` repair, which bounds the run (4 h) |
| `RECOVER_READS_MAX` | `32` | Packlet headers that `kleya space gc` or `kleya space recover` reads at the same time |
| `RECOVER_LOST_FILES_MAX` | `10_000` | Lost files that `kleya space recover` lists for one workspace or root |
| `RECOVER_LOST_BYTES_MAX` | `8_388_608` | Total size of the paths in that list, as the reply encodes them (8 MiB) |
| `RECORD_TIME_SKEW_SECONDS` | `300` | Largest accepted difference between a record's timestamp and the store's time for the object |
| `RECORD_PUT_TIMEOUT_SECONDS` | `60` | Time limit for writing one signed record, including retries |
| `LEASE_MARKS_MAX` | `4_096` | Workspaces remembered in one host's `lease-marks.json` |
| `LEASE_MARK_ENTRY_BYTES_MAX` | `256` | Largest encoded entry in `lease-marks.json` |
| `LEASE_MARKS_BYTES_MAX` | `1_048_576` | Largest `lease-marks.json` a host will read |
| `SIGNED_EPOCHS_MAX` | `32` | Epochs and keys that a host remembers for one lease it holds, one for each restart that stored no lease |
| `LOCAL_STORE_RECORD_BYTES_MAX` | `1_024` | Largest `store.json` a host will read |
| `FLUSH_ERROR_CHARS_MAX` | `1_024` | Characters of an error that the status of a workspace repeats (`space-daemon`) |
| `STORE_COPIES_MAX` | `16` | Copy windows in one `SpaceManifest` |
| `STORE_COPY_WINDOW_SECONDS_MAX` | `604_800` | Longest copy window (7 days) |
| `RECOVER_FAILURES_MAX` | `1_000` | Failing records listed in one `recover-report` |
| `RECOVER_FAILURE_KEYS_BYTES_MAX` | `131_072` | Total length of the object keys listed in one `recover-report` |
| `COLD_READ_JUKEBOX_SECONDS` | `5` | Window during which a cold read that no source can serve returns `NFS3ERR_JUKEBOX`. On macOS its reply waits instead |
| `COLD_READ_TIMEOUT_SECONDS` | `15` | Hard bound before an unreachable cold chunk returns `NFS3ERR_IO` |
| `COLD_READ_BACKOFF_MIN_MS` / `MAX_MS` | `50` / `1_000` | Wait before a cold chunk is asked for again, which doubles each time |
| `HYDRATION_INFLIGHT_CHUNKS_MAX` | `64` | Concurrent chunk flights per daemon |
| `HYDRATION_FILE_INFLIGHT_MAX` | `16` | Chunks of one file that one request or flush waits for at the same time |
| `HYDRATION_PREFETCH_INFLIGHT_MAX` | `16` | Portion of those flights available to prefetch and read-ahead |
| `HYDRATION_PREFETCH_QUEUED_MAX` | `1_024` | Chunks that wait or fly for prefetch alone |
| `PACKED_READ_BYTES_MAX` | `65_536` | Bytes that one request for several chunks covers, with those in between |
| `PACKED_READ_GAP_BYTES_MAX` | `16_384` | Bytes between two chunks of a packlet that one request covers |
| `PACKED_READ_CHUNKS_MAX` / `PACKED_READ_CANDIDATES_MAX` | `64` / `256` | Chunks that one request brings beside its own / waiting chunks considered for it |
| `PACKED_READ_CONTENT_BYTES_MAX` | `1_048_576` | Content of the chunks that one request brings beside its own |
| `HYDRATION_ATTEMPT_TIMEOUT_MS` | `5_000` | Time without a byte after which an attempt against one source ends. An attempt that lasts longer in total counts as slow |
| `HYDRATION_ATTEMPT_TOTAL_MS` | `30_000` | Bound on such an attempt while bytes arrive |
| `HYDRATION_RULES_MAX` | `64` | Maximum rules in one `HydrationPolicy` |
| `HYDRATION_SOURCE_CONCURRENCY_DEFAULT` / `MAX` | `16` / `64` | Concurrent attempts per source |
| `HYDRATION_SAMPLES_MAX` / `MIN` | `64` / `8` | Outcomes retained per source / needed before they affect ranking |
| `HYDRATION_SAMPLE_TTL_SECONDS` | `300` | Age at which an outcome is discarded |
| `HYDRATION_HIT_RATE_FLOOR` | `64` | Lowest hit rate that counts in the cost of a source, as its denominator (`1/64`) |
| `HYDRATION_FAILURES_MAX` / `HYDRATION_COOLDOWN_SECONDS` | `3` / `5` | Consecutive failures after which a source ranks last / for how long |
| `HYDRATION_EXPLORE_INTERVAL` / `UNKNOWN` | `16` / `4` | Prefetch flights for each attempt that tries out another source / while that source has too few outcomes to be ranked |
| `HEDGE_DELAY_MIN_MS` / `DEFAULT` / `MAX` | `10` / `100` / `1_000` | Bounds and unsampled default for the hedge delay |
| `HEDGE_BUDGET_PERCENT` / `HEDGE_WINDOW_FLIGHTS` | `10` / `256` | Maximum hedged share of recent foreground flights / how many of them count |
| `HEDGE_ALLOWANCE` | `8` | Hedges that are allowed however few flights there have been |
| `READAHEAD_CHUNKS_MIN` / `MAX` | `4` / `32` | Sequential read-ahead window |
| `READAHEAD_FILES_MAX` | `1_024` | Inodes with tracked sequential state |
| `PREFETCH_MAX_FILES` / `PREFETCH_WINDOW_FILES_MAX` | `32` / `128` | Files in the first batch of a directory prefetch / in the largest one |
| `PREFETCH_MAX_BYTES` / `PREFETCH_SCAN_ENTRIES_MAX` | `1_048_576` / `512` | Bytes of the files in one batch / directory entries looked at for it |
| `PREFETCH_DIRECTORIES_MAX` | `1_024` | Directories with tracked prefetch state |
| `PEER_REFRESH_SECONDS` | `60` | Interval for reading `peers/` and dialing peers without a session |
| `PACKLET_DISCOVERY_CONCURRENCY` | `64` | Concurrent packlet header reads |
| `PACKLET_DISCOVERY_INTERVAL_MS` | `1_000` | Minimum gap between S3 packlet listings |
| `FILE_BYTES_MAX` | `17_179_869_184` | Largest file in a Space (16 GiB) |
| `EXPORT_TOKEN_BYTES` | `16` | Random bytes in a single-use export token (32 hex characters) |
| `NFS_CONNECTIONS_MAX` | `16` | Concurrent NFS connections served per mount |
| `NFS_INFLIGHT_RPCS_MAX` | `128` | Concurrent RPCs per NFS connection |
| `NFS_COLD_RPCS_MAX` | `96` | Portion of those RPCs that may wait for the store, a peer or an inode lock. A `WRITE3` behind local changes of its file does not count |
| `CACHE_LOW_WATER_PERCENT` | `90` | Share of `cache_max_gib` that eviction reduces the chunk cache to |
| `CACHE_RECENCY_PERSIST_SECONDS` | `10` | Maximum age of an unpersisted access order of the chunk cache |
| `PREFETCH_PROTECT_SECONDS` | `60` | Time an unread prefetched chunk is protected from early eviction |
| `DISK_RESERVE_PERCENT` / `DISK_RESERVE_BYTES_MAX` | `5` / `10_737_418_240` | Free space the chunk cache leaves on its volume: the smaller of the two (10 GiB) |
| `CACHE_RECORDS_MEMORY_BYTES` | `4_194_304` | Memory for pages of the database that holds the cache's records (4 MiB) |
| `DECODED_LIST_CHUNKS_MIN` | `256` | Chunks from which on the list of a file stays decoded in memory |
| `DECODED_CHUNKS_MAX` | `1_048_576` | Chunks in all lists that stay decoded, about 48 MiB |
| `CACHE_FILE_LOCKS` | `64` | Locks over the files of cached chunks, chosen by digest |
| `CACHE_EVICT_STEP_CHUNKS` | `64` | Chunks that eviction removes before it lets go of the key |
| `CACHE_EVICT_RETRY_BYTES` | `1_048_576` | Least that is evicted before an extent is written again that the volume had no room for (1 MiB) |
| `CACHE_SPACE_SETTLE_MS` / `CACHE_SPACE_POLL_MS` | `1_000` / `10` | Time a volume has to report the space of removed files as free, and the pause between two looks at it |
| `STORE_RESERVE_BYTES` | `67_108_864` | Free space that a write to a file leaves on the volume of the local store (64 MiB) |
| `STORE_RECORDS_BYTES` | `16_777_216` | Free space without which the local database is not written (16 MiB) |
| `STORE_INODE_RECORD_BYTES` | `1_024` | Space that is counted for each file when a renamed directory marks many files at once |
| `STORE_RESERVE_FILE_BYTES` | `33_554_432` | Size of the file that is given up to remove a file on a full volume (32 MiB) |
| `STORE_SYNC_DELAY_MS` | `1_000` | Longest time that a change which nobody waits for is not synced, unless the disk is slower |
| `STORE_SYNC_AT_CHANGES` | `256` | Changes from which on the local store is synced without that delay |
| `STORE_SYNC_AT_EXTENTS` | `128` | The same for new and replaced extents (8 MiB) |
| `STORE_SYNC_AHEAD_CHANGES` | `32` | Changes from which on the database file is synced once before writers are held up |
| `STORE_BACKLOG_CHANGES_MAX` | `1_024` | Changes that are not synced from which on every write waits for a sync |
| `STORE_BACKLOG_EXTENTS_MAX` | `512` | The same for new and replaced extents (32 MiB) |
| `STORE_SYNC_THREADS` | `16` | Extents that are synced at the same time |
| `STORE_PATH_BYTES_MAX` | `768` | Longest path of a chosen place, with the name of the Space. macOS allows 1,024 bytes for a whole path, and the files of the store lie below it |
| `STORE_LOCATION_BYTES_MAX` | `32_768` | Largest `store-location.json` or `place.json` a host will read (32 KiB) |
| `STORE_PLACE_CHECK_TIMEOUT_SECONDS` | `5` | Limit on looking at a chosen place, whose volume may not answer |
| `STORE_COPY_BUFFER_BYTES` | `1_048_576` | Read at once when a store is copied or compared (1 MiB) |
| `HOST_FILES_PATH_BYTES_MAX` | `4_096` | Longest path of a directory for [host files](09-host-files.md) |
| `HOST_FILES_ERROR_CHARS_MAX` | `256` | Longest reason why it cannot be used |
| `HOST_FILES_PROJECT_FILES_MAX` | `256` | Settings files of projects that `kleya space exec` reads for each tool. With more, it leaves the tool alone |
| `HOST_FILES_SETTINGS_BYTES_MAX` | `1_048_576` | Largest settings file that it reads (1 MiB). With a larger one, it leaves the tool alone |
| `HOST_FILES_LOOK_TIMEOUT_MS` | `10_000` | Longest time for the whole look: the versions of uv, the lists of files, and reading. On a new Node the files can have to come from the bucket first |
| `HOST_FILES_COUNT_TIMEOUT_MS` | `2_000` | Time in which `status` adds up sizes. After that it shows what it has as a lower bound |
| `STORE_MOVE_ANSWER_SECONDS` | `1` | Longest wait for an answer to `MoveStore` |
| `STORE_MOVE_PROGRESS_SECONDS` | `5` | Time between two lines of progress |
| `STORE_MOVE_ABANDONED_SECONDS` | `10` | Time without an open request after which a move is cancelled |
| `CREATE_ATTEMPTS_MAX` | `8` | Attempts of one size-setting `CREATE3`, each of which fails if the name has come to stand for another file while it waited |
| `NFS_ACCEPT_RETRY_DELAY_MS` | `100` | Pause after a failed accept |
| `PEER_LOOKUP_TIMEOUT_MS` | `1_000` | Limit on identifying a connecting socket's owner on Linux |
| `OS_MOUNT_TIMEOUT_SECONDS` | `20` | Limit on the operating system's mount command, with the check of the mountpoint before it |
| `OS_UNMOUNT_TIMEOUT_SECONDS` | `10` | Limit on writing back and unmounting a mountpoint, and again on forcing it |
| `EARLY_WRITE_BACK_LEAD_SECONDS` | `120` | Time before the end of a grant from which on the mount is written back again and again |
| `EARLY_WRITE_BACK_PAUSE` | `5 s` | Pause between two of these write-backs |
| `LAST_WRITE_BACK_TIMEOUT` | `45 s` | Limit on writing back and unmounting a Space whose grant has ended |
| `LAST_WRITE_BACK_PATIENCE` | `5 s` | Longest time for which a request waits for that |
| `OS_LEFT_UNMOUNT_TIMEOUT_SECONDS` | `15` | Limit on removing the mount that an earlier daemon has left |
| `SERVER_PROBE_TIMEOUT_MS` | `1_000` | Limit on finding out whether a mount still has a server |
| `FORCE_ATTEMPTS_MAX` | `8` | Times that the calls of a mount are ended before it is removed by force, if the kernel cannot be told to refuse them |
| `FORCE_PAUSE_MS` | `250` | Pause between two of these |
| `STUCK_MOUNT_SETTLE_MS` | `1_000` | Time that programs have to let go of a mount that was removed by force |
| `NFS_REVOKE_DRAIN_SECONDS` | `2` | Shortest time a revoked server answers `NFS3ERR_STALE` before a forced teardown closes it |
| `EXPORT_PATH_BYTES_MAX` | `1_024` | Longest export path in a `MNT` call |
| `PEER_LOOKUP_ATTEMPTS_MAX` | `3` | Readings of `/proc/net/tcp` for one connection |
| `PEER_ROW_BYTES_MAX` | `1_024` | Longest row of `/proc/net/tcp` that is read |
| `OS_COMMAND_KILL_TIMEOUT_MS` | `500` | Limit on ending and reaping a mount command that was stopped |
| `OS_MOUNT_TABLE_TIMEOUT_SECONDS` | `3` | Limit on reading the mount table after an unmount. Something counts as mounted if it takes longer |
| `OS_MOUNT_PREPARE_TIMEOUT_SECONDS` | `8` | Limit on reading the mount table before a mount, which fails without it |
| `OS_COMMAND_OUTPUT_BYTES_MAX` | `4_096` | Error output of a mount command that is kept |
| `KEY_GENERATIONS_MAX` | `256` | Key generations of one Space, and so the number of revocations and rotations plus one |
| `ACCESS_REVOCATIONS_MAX` | `512` | Revocation entries of one `SpaceAccess` record. A revocation adds one, and a recovery one for everybody and one for each member that the owner names |
| `ACCESS_REMOVED_MAX` | `63` | Members that the owner names in one recovery of a lost access record |
| `ACCESS_UNLISTED_MAX` | `1_024` | Key generations missing from every known access record that one recovery tests |
| `ACCESS_UNOPENED_KEYS_BYTES_MAX` | `524_288` | Total length of the keys that a recovery lists for objects of unopened generations, in bytes (512 KiB) |
| `ACCESS_WRITINGS_MAX` | `4_096` | Leases and shared roots that a recovery shows, and hosts that it asks about |
| `ACCESS_BRANCHES_MAX` | `8` | Conflicting access records that one new record replaces |
| `ACCESS_HELD_MAX` | `256` | Objects under `access-held/` that one command looks at |
| `ACCESS_MEMBERS_MAX` | `256` | Members to whom one `SpaceAccess` record carries new keys |
| `ACCESS_LEASES_MAX` | `256` | Leases kept in one `SpaceAccess` record for repair |
| `ACCESS_RECORD_BYTES_MAX` | `786_432` | Largest `access.signed` a host will read (768 KiB) |
| `ACCESS_POLL_SECONDS` | `60` | Time between two reads of `access.signed` by an attached host |
| `ACCESS_READ_TIMEOUT` | `30 s` | Time after which a host gives up a request that reads the access record, as if the store could not be reached (`space-daemon`) |
| `ACCESS_ATTEMPTS_MAX` | `3` | Attempts to publish an access record, to attach, or to run a worker request with the current keys, when another change comes first |
| `ACCESS_NOTICE_TIMEOUT_SECONDS` | `10` | Limit on telling hosts about a new access record |
| `SPACE_FORMAT` | `2` | Newest format of the data that hosts of a Space store for each other which this build knows. A Space without a `SpaceFormat` record has format 1 |
| `PEER_REVISION_BYTES_MAX` | `64` | Longest `revision` in a `PeerPresence`, in bytes of printable ASCII without spaces |
| `FORMAT_RECORD_BYTES_MAX` | `16_384` | Largest `format.signed` a host will read (16 KiB) |
| `FORMAT_ATTEMPTS_MAX` | `5` | Attempts of one `raise-format` to replace the record when another one comes first |

Compile-time assertions in `space-core::limits` verify `0 < REFUSED_WRITES_NAMED < REFUSED_WRITES_MAX`, `INLINE_FILE_BYTES_MAX < CHUNK_MIN_BYTES`, `CHUNK_MIN_BYTES < CHUNK_AVG_BYTES`, `CHUNK_AVG_BYTES == SINGLE_CHUNK_BYTES_MAX`, `CHUNK_AVG_BYTES < CHUNK_MAX_BYTES`, `CHUNK_MAX_BYTES < PACKLET_TARGET_BYTES`, `PACKLET_TARGET_BYTES <= PACKLET_MAX_BYTES`, `COLD_READ_JUKEBOX_SECONDS < COLD_READ_TIMEOUT_SECONDS`, `COLD_READ_BACKOFF_MIN_MS < COLD_READ_BACKOFF_MAX_MS`, `COLD_READ_BACKOFF_MAX_MS < COLD_READ_JUKEBOX_SECONDS * 1_000`, `3 * LEASE_HEARTBEAT_SECONDS <= LEASE_STRICT_GRACE_SECONDS`, `COLD_READ_JUKEBOX_SECONDS < LEASE_HEARTBEAT_SECONDS`, `HYDRATION_PREFETCH_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX`, `HYDRATION_FILE_INFLIGHT_MAX < HYDRATION_INFLIGHT_CHUNKS_MAX`, `HYDRATION_PREFETCH_INFLIGHT_MAX <= PREFETCH_MAX_FILES`, `PREFETCH_MAX_FILES < PREFETCH_WINDOW_FILES_MAX`, `PREFETCH_WINDOW_FILES_MAX <= PREFETCH_SCAN_ENTRIES_MAX`, `PREFETCH_WINDOW_FILES_MAX <= HYDRATION_PREFETCH_QUEUED_MAX`, `CHUNK_MAX_BYTES <= PREFETCH_MAX_BYTES`, `PACKED_READ_GAP_BYTES_MAX < PACKED_READ_BYTES_MAX`, `PACKED_READ_BYTES_MAX <= CHUNK_AVG_BYTES`, `PACKED_READ_CHUNKS_MAX <= PACKED_READ_CANDIDATES_MAX`, `CHUNK_MAX_BYTES <= PACKED_READ_CONTENT_BYTES_MAX`, `PACKED_READ_CANDIDATES_MAX <= HYDRATION_PREFETCH_QUEUED_MAX`, `HYDRATION_ATTEMPT_TIMEOUT_MS < COLD_READ_TIMEOUT_SECONDS * 1_000`, `COLD_READ_TIMEOUT_SECONDS * 1_000 < HYDRATION_ATTEMPT_TOTAL_MS`, `1 <= HYDRATION_SOURCE_CONCURRENCY_DEFAULT <= HYDRATION_SOURCE_CONCURRENCY_MAX <= HYDRATION_INFLIGHT_CHUNKS_MAX`, `HYDRATION_SAMPLES_MIN < HYDRATION_SAMPLES_MAX`, `HYDRATION_COOLDOWN_SECONDS < HYDRATION_SAMPLE_TTL_SECONDS`, `HYDRATION_EXPLORE_INTERVAL_UNKNOWN < HYDRATION_EXPLORE_INTERVAL`, `HEDGE_DELAY_MIN_MS < HEDGE_DELAY_DEFAULT_MS`, `HEDGE_DELAY_DEFAULT_MS < HEDGE_DELAY_MAX_MS`, `HEDGE_DELAY_MAX_MS < HYDRATION_ATTEMPT_TIMEOUT_MS`, `READAHEAD_CHUNKS_MIN < READAHEAD_CHUNKS_MAX`, `READAHEAD_CHUNKS_MAX <= HYDRATION_PREFETCH_QUEUED_MAX`, `PACKLET_DISCOVERY_INTERVAL_MS < HYDRATION_ATTEMPT_TIMEOUT_MS`, `2 * RECORD_PUT_TIMEOUT_SECONDS < RECORD_TIME_SKEW_SECONDS`, `ACCESS_POLL_SECONDS < RECORD_TIME_SKEW_SECONDS`, `RECORD_TIME_SKEW_SECONDS < STORE_COPY_WINDOW_SECONDS_MAX`, `LEASE_MARKS_MAX * LEASE_MARK_ENTRY_BYTES_MAX <= LEASE_MARKS_BYTES_MAX`, `3 * GIT_LOCK_RENEW_SECONDS <= GIT_LOCK_TTL_SECONDS`, `4 * FLUSH_COMMIT_SECONDS_MAX <= GC_RETENTION_SECONDS`, `CLAIM_TIMEOUT_SECONDS < GIT_LOCK_TTL_SECONDS`, `CLAIM_TIMEOUT_SECONDS < SHARED_POLL_SECONDS`, `SLICE_CAS_ATTEMPTS_MAX < ROOT_HISTORY_MAX`, `4 * LISTING_PART_BYTES <= SNAPSHOT_DECOMPRESSED_BYTES_MAX`, `SHARED_REFS_BYTES_MAX <= REPO_FILE_BYTES_MAX`, `CLAIM_REUSE_LOCK_SECONDS + GC_RETENTION_SECONDS <= CLAIM_RETENTION_SECONDS`, `CLAIM_B64_MAX == 4 * ceil(CLAIM_BYTES_MAX / 3)`, `2 * CLAIM_B64_MAX < CLAIM_RECORD_BYTES_MAX`, `8 * GRANT_WORKSPACES_MAX * WORKSPACE_NAME_BYTES_MAX < CLAIM_RECORD_BYTES_MAX`, `KEY_GENERATIONS_MAX + 4 * (ACCESS_REMOVED_MAX + 1) <= ACCESS_REVOCATIONS_MAX`, `4 * KEY_GENERATIONS_MAX <= ACCESS_UNLISTED_MAX`, `SNAPSHOT_DEBOUNCE_MS < FLUSH_INTERVAL_MIN_SECONDS * 1_000`, `STORE_MOVE_ANSWER_SECONDS < STORE_MOVE_PROGRESS_SECONDS`, `2 * STORE_MOVE_ANSWER_SECONDS < STORE_MOVE_ABANDONED_SECONDS`, `FLUSH_INTERVAL_MIN_SECONDS < FLUSH_DELAY_MAX_SECONDS`, `FLUSH_DELAY_MAX_SECONDS < FLUSH_INTERVAL_MAX_SECONDS`, `FLUSH_RETRY_MAX_SECONDS < FLUSH_INTERVAL_MAX_SECONDS`, `FLUSH_INTERVAL_MAX_SECONDS < FLUSH_COMMIT_SECONDS_MAX`, `CACHE_LOW_WATER_PERCENT < 100`, `DISK_RESERVE_PERCENT < 100`, `CACHE_RECENCY_PERSIST_SECONDS < PREFETCH_PROTECT_SECONDS`, and `FILE_BYTES_MAX % LOCAL_EXTENT_BYTES == 0`. `space-nfs::limits` verifies `EXPORT_TOKEN_BYTES >= 16`, `NFS_COLD_RPCS_MAX < NFS_INFLIGHT_RPCS_MAX`, `STORE_RESERVE_FILE_BYTES + STORE_RECORDS_BYTES <= STORE_RESERVE_BYTES`, `2 * STORE_RECORDS_BYTES <= STORE_RESERVE_FILE_BYTES`, `FILE_BYTES_MAX / CHUNK_MIN_BYTES <= DECODED_CHUNKS_MAX`, `CACHE_EVICT_STEP_CHUNKS > 0`, `RECLAIM_BATCH_FILES < RECLAIM_SCAN_FILES_MAX`, `OS_MOUNT_TABLE_TIMEOUT_SECONDS < OS_MOUNT_PREPARE_TIMEOUT_SECONDS`, `2 * OS_MOUNT_PREPARE_TIMEOUT_SECONDS < OS_MOUNT_TIMEOUT_SECONDS`, `0 < CACHE_FILE_LOCKS <= 256`, `CACHE_SPACE_POLL_MS < CACHE_SPACE_SETTLE_MS`, `CACHE_EVICT_RETRY_BYTES >= CHUNK_MAX_BYTES` and `CACHE_SPACE_SETTLE_MS < 1_000 * CACHE_RECENCY_PERSIST_SECONDS`, and `space-daemon::limits` verifies that `OS_MOUNT_PREPARE_TIMEOUT_SECONDS + OS_MOUNT_TIMEOUT_SECONDS` and `2 * (OS_UNMOUNT_TIMEOUT_SECONDS + OS_MOUNT_TABLE_TIMEOUT_SECONDS) + NFS_REVOKE_DRAIN_SECONDS` are each shorter than its `IPC_TIMEOUT`, that `OS_UNMOUNT_TIMEOUT_SECONDS + LEFT_OUT_FLUSH_TIMEOUT` is shorter than its `IPC_TIMEOUT`, that `ACCESS_READ_TIMEOUT` is shorter than `ACCESS_POLL_SECONDS`, that `LEASE_UPDATE_TIMEOUT` is shorter than its `IPC_TIMEOUT`, that `RECLAIM_POLL_INTERVAL` is shorter than `RECLAIM_QUIET_SECONDS`, that `PEER_REDIAL_BACKOFF_MIN` is shorter than `PEER_REDIAL_BACKOFF_MAX` and that shorter than `PEER_SESSION_STEADY`, that `LEASE_WATCH_INTERVAL` is shorter than `LEASE_HEARTBEAT_SECONDS`, that `CLAIM_TIMEOUT_SECONDS` is shorter than `CLAIM_REPEAT_LIMIT` and longer than ten times `CLAIM_RETRY_PAUSE`, that `CLAIMS_PER_WORKSPACE_MAX < CLAIMS_SHOWN_MAX < CLAIM_RECORDS_MAX`, that `SHARED_PASS_GAP` is shorter than `SHARED_POLL_SECONDS`, that twice `SHARED_FIRST_TIMEOUT` is shorter than its `IPC_TIMEOUT`, that `NFS_COLD_RPCS_MAX < NAME_CALLS_MAX`, and that `2 * (LEASE_LAST_CHECK_ATTEMPT + LEASE_LAST_CHECK_PAUSE)` is at most `COLD_READ_JUKEBOX_SECONDS`.


`SpaceId` is computed deterministically as `blake3::hash(b"kleya-space-pubkey-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`. Every `HybridSignature` signs and verifies a domain-separated byte transcript `b"kleya-space-sig-v1\0" || <record_tag_ascii> || b"\0" || <canonical_cbor_payload_without_signature>`; verification succeeds only when both the `ML-DSA-65` and `Ed25519` halves pass. For member-signed S3 records (`PeerPresence`, `WorkspaceLease`, `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `GitRefLock`, `QuarantineRecord`, `ClaimRecord`), verifiers require either `grant = null` with `BLAKE3(signer_public_key) == space_id` (root signer) or a root-signed `SpaceGrant` matching `space_id`, `member`, `signer_public_key`, and (for mutating records) `role == "writer"` and allowed `workspaces`. A record that belongs to a shared slice (`SliceRoot`, `OpHeadRecord`, or a `SnapshotHeader` with `workspace = null`) requires a writer grant whose `workspaces` is empty. The grant must have been live when the store received the record; see ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records). A grant that is live at that time but expired at the time of reading is sufficient. `CommitAttestation` (`record_tag = "commit-attestation"`) is signed with the active `CommitSigningCert.commit_public_key` rather than a root or member key.

---

## Entities

- **`SpaceConfig`** — local per-Space configuration record (`~/.config/kleya/spaces/<space>.json`, overridable via `KLEYA_SPACES_DIR` and written atomically at mode `0600`) holding `space_name`, `space_id`, `bucket`, `prefix`, optional `endpoint_url` and `region`, `key_store`, optional `key_selector` (required when `key_store == "op"`), `cache_max_gib`, `commit_signing` (`bool`, default `true`), `credential_sources` (`SessionSources`), optional `author_template` (`AuthorIdentity`), optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `host_files` (`HostFilesConfig`) with the tools that keep their files in the mount.
- **`HostFilesConfig`** — `disabled`, the tools (`pnpm`, `uv`, `cargo`) for which [host files](09-host-files.md) are off in this Space. `AttachGrant` carries it.
- **`HostFilesStatus`** — what one workspace has outside the mount: its directory, and the size for each tool.
- **`HydrationPolicy` & `HydrationRule`** — operator overrides for the [choice of chunk sources](03-sparse-storage-and-s3.md#hydration-source-selection). The policy holds an optional `local_site` (the `SiteLabel` that a local `kleya space mount` signs into the grant) and an ordered `rules` list. Each rule holds a `reader` selector, a `source` selector, a `strategy` (`HydrationStrategy`) and an optional `max_concurrency`, which a `never` rule cannot have. A selector is `*`, a `SiteLabel` or an `IrohEndpointId`; a source selector may also be `s3`. `*` matches every member, and as a source also `s3`.
- **`SealedEnvelope`** — self-contained AEAD wrapper (`version`, `key_id`, 32-byte random `salt_b64`, 12-byte `nonce_b64`, `ciphertext_b64`) used for every S3 control record so no workspace names, peer addresses, or VCS pointers appear in plaintext at rest.
- **`SpaceManifest`** — root metadata decrypted from `manifest.sealed` in S3: `version` (`1`), `space_id`, `space_name`, `root_public_key` (`HybridSigningPublicKey` whose `BLAKE3` digest equals `space_id`), `vcs` (`VcsMode`), `created_at`, `key_check_b64` (AEAD verification tag), `default_ignore` patterns, `store_copies` (up to `STORE_COPIES_MAX` `StoreCopyWindow` entries, normally empty), and root `signature` (`HybridSignature`). It contains no wrapped private key material.
- **`KeyEnvelope`** — local operator keyring record unlocked exclusively by `kleya` CLI binding `space_id` to its 32-byte FIPS 204 `ML-DSA-65` seed (`mldsa65_seed_b64`, reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`), 32-byte `Ed25519` seed (`ed25519_seed_b64`), and 32-byte master AEAD key (`master_aead_key_b64`) inside a native store (`< 400` bytes JSON, within Windows Credential Manager's 2560-byte limit) or `0600` file.
- **`SpaceGrant`** — root-signed capability (`HybridSignature`) issued to a `member` (`IrohEndpointId` owned by that host's `kleyad`) and binding `member_public_key` (`HybridSigningPublicKey` generated in `kleya-spaced` RAM), authorizing `role` (`writer` or `reader`), allowed `workspaces` (empty on `writer` grants authorizes all workspaces; non-empty restricts mutations to listed workspaces), `issued_at`, `expires_at`, `key_id`, which names the generation that was current when the grant was signed, and `revocations`, which lists the revocations of this member and of everybody in the access record of that generation by their `key_id`. The list is empty unless the member was revoked before or a lost record was replaced. An optional `site` (`SiteLabel`) names the network location of the member. It is covered by the root signature and never affects authorization. A `BLAKE3`-derived domain subkey bundle accompanies enrollment only over an encrypted channel.
- **`SpaceAccess`** — root-signed record at `access.signed` stating who has lost access and which keys are current: `key_id`, `replaces` (the key IDs of all records before it), `revocations` (`member`, which is null for everybody, `key_id`, `revoked_at`), `deliveries` of the current keys to members, and `details`, an envelope with the keys for reading earlier content and the last good leases of revoked members. Members appear only as `<endpoint_mac>` tokens. Apart from `deliveries` and `details`, the record is signed but not encrypted, because a host must read it before it has the current keys. See [Access record and key generations](03-sparse-storage-and-s3.md#access-record-and-key-generations).
- **`SpaceFormat`** — root-signed record at `format.signed`, carrying `space_id`, `format` (`u32 >= 2`) and `signature`, with the record tag `space-format`. It says up to which format hosts may store data in the Space. Its fields never change, in no format, because a host of any later or earlier version has to read it.
- **`PeerPresence`** — per-node S3 record decrypted from `peers/<endpoint_mac>.sealed` carrying `space_id`, `endpoint_id`, `member_public_key`, optional `grant` (`SpaceGrant`), `relay_url`, `direct_addrs`, `leased_workspaces`, `key_id` (the generation this host holds), `mlkem768_encaps_key_b64` (the daemon's key for receiving new ones), optional `revision` and `format` (the build of its `kleya-spaced`, at most `PEER_REVISION_BYTES_MAX` characters, and the `SPACE_FORMAT` of that), `updated_at`, and member `signature`. A presence without the last two is of a host from before format 2. They are for display, and no host decides anything by them.
- **`WorkspaceLease`** — persistent S3 CAS record decrypted from `leases/ws-<ws_mac>.sealed` carrying `space_id`, `workspace`, nullable `holder` (`IrohEndpointId`, `null` when released), nullable `holder_public_key` (`HybridSigningPublicKey`), monotonic `epoch` (`u64 >= 1`), `mode` (`optimistic` or `strict`), `root_snapshot` (`Blake3Digest`), `vcs` (`jj`, `git`, or `both`), `updated_at`, `signer_public_key`, optional `grant`, and `signature`.
- **`LeaseMarks`** — host-local file `<state_dir>/<space>/lease-marks.json` (`0600`) recording the newest lease this host has accepted for each workspace: `epoch`, `updated_at` and `root_snapshot`, keyed by `<ws_mac>` so that it contains no workspace names. `roots` (`RootMarks`) holds the same for each `SliceRoot`, with `seq` in place of `epoch`.
- **`LocalStoreRecord`** — plaintext `0600` file `store.json` in a host's [local store](05-loopback-nfs-and-recovery.md#retained-local-store), holding `version` (`1`), `space_id`, the random `local_disk_salt_b64` from which `k_local` is derived, and `flushed`. The salt is not secret; the store cannot be opened without `k_local_root`. `flushed` is true only while the store is closed or locked and every workspace edit, contribution, change that this host may publish as shared, and commit attestation in it is stored in the bucket and none is in quarantine, so that a daemon without keys can tell.
- **`StoreLocation`** — plaintext `0600` file `<state_dir>/<space>/store-location.json` that says where the [local store](05-loopback-nfs-and-recovery.md#place-of-the-local-store) lies: `version` (`1`), `current`, and optionally `leftover` and `takeover`. Each place is a `StorePlace`, and no two are the same.
- **`StorePlace`** — `"default"`, or the absolute `path` of `<dir>/<space>` without symbolic links and its `place_id`.
- **`StorePlaceMarker`** — plaintext `0600` file `place.json` in a chosen place, holding `version` (`1`) and the random `place_id`.
- **`DurabilityStatus`** — one `WorkspaceDurability` for each workspace that the host holds, or held until it was fenced (flush state, unflushed file and byte counts, time of the last flush by this host and its error), and the set of `UnpublishedArea` (`repo`, `artifacts`, `shared`, `quarantine`) with data that can be read only on this host. A workspace whose only edits are deletions, renames or metadata is `pending` with no unflushed files. `shared` (`SharedPublicationStatus`) says whether changes in `repo/`, `artifacts/` and `shared/` wait to be stored, when that and the last look at other hosts succeeded, the last error, which copies of refs and files are left because two hosts changed the same one, and what stays on this host. `scope` is `shared` on a host that publishes in the shared slices and `contribution` on any other.
- **`HydrationStatus`** — part of the `status` response: the `site` of this host, one `HydrationSourceStatus` for each connected source (label, strategy, running attempts, hits, misses, failures, hedge wins and, from `HYDRATION_SAMPLES_MIN` recent outcomes on, latency), `policy_blocked_reads`, and a `CacheStatus` with the size, limit, evictions and uncached chunks of the chunk cache. The counters start with the daemon. It is absent from the status of a daemon that has had no grant since it started.
- **`StoreCopyWindow`** — root-signed statement inside `SpaceManifest` that objects stored between `copied_after` and `copied_before` were copied from another bucket, so their storage time is not their writing time.
- **`SliceRoot`** — S3 CAS head pointer decrypted from `roots/union_cas.sealed` and `roots/coord.sealed` carrying `space_id`, `slice` (`union-cas` or `coord`), monotonic `seq` (`u64 >= 1`), `root_snapshot` (`Blake3Digest`), optional `repaired_seq`, `previous`, `updated_at`, `author_endpoint`, `signer_public_key`, optional `grant`, and `signature` so cold mounts hydrate non-workspace slices when zero peers are online. `previous` names the snapshots of up to `ROOT_HISTORY_MAX` roots directly before this one, the latest first. A host finds in it whether a write whose answer it has missed took effect, and whether this root continues the one that it applied last.
- **`OpHeadRecord`** — signed `jj` operation-head marker decrypted from `refs/op_heads/<op_mac>.sealed` carrying `space_id`, `op_id`, `workspace` (`null` for a host that leases none), `created_at`, `signer_public_key`, optional `grant`, and `signature`.
- **`ClaimRecord`** — member-signed record at `refs/claims/<claim_mac>.sealed` for one file in [`shared/claims/`](02-namespace-and-vcs.md#coordination-in-shared). It holds the `name`, the `workspace` that holds the claim (`null` for a host without one), `state` (`held` or `released`), `content_b64`, `claimed_at`, `author_endpoint`, `signer_public_key`, `signature`, and a `grant`, which is always present, because a claim lasts no longer than its grant.
- **`InodeEntry` & `ChunkRef`** — directory Merkle tree nodes mapping relative names to file mode (setuid and setgid bits are always cleared), byte size (at most `FILE_BYTES_MAX`), `mtime_ns`, and payload descriptor (`Inline`, `SingleChunk`, `Chunked`, `Symlink`, or `Dir`).
- **`SnapshotHeader`** — signed root descriptor for a non-scratch slice revision (`space_id`, `slice`, optional `workspace`, `epoch`, `seq`, optional `parent_snapshot`, `root_tree`, `created_at`, `author_endpoint`, `signer_public_key`, optional `grant`, `signature`). A `leased-workspace` snapshot may carry two more digests of directories that belong to the workspace but lie outside `ws/<ws>/`. `worktree_tree` holds `repo/.git/worktrees/<ws>/`, so the workspace's branch, index and per-worktree refs move with its files. `linked_tree` holds the [contribution](02-namespace-and-vcs.md#contributions) of the host: a `head` file that names the workspace's current commit, `repo/` and `artifacts/`. If there is a contribution that the snapshot does not have, because it could not be stored or was not [taken over](02-namespace-and-vcs.md#contributions) before a quarantine, the snapshot has neither of the two and `lacks_contribution` instead. Most of what a snapshot lists stands in further snapshots of the same slice, its parts, each with `is_part` set. A part has none itself, and no record names one. A `union-cas` snapshot may name up to `LISTING_PARTS_MAX` of them in `parts`. A `leased-workspace` snapshot always has a `files_part`, and may have a `listed_tree` and `parts` for its contribution, as described in [Snapshots in parts](03-sparse-storage-and-s3.md#snapshots-in-parts).
- **`PackletHeader` & `PackletIndexEntry`** — plaintext 56-byte framing prefix + AEAD-encrypted chunk table at offset 56 of each `.spack` object mapping `chunk` (`Blake3Digest`) to `(frame_offset, frame_len, uncompressed_len)` and implicit 1-based frame counter nonce.
- **`AuthorIdentity` & `SealedCredentials`** — public per-workspace VCS attribution (`author_name`, `author_email`) and ChaCha20-Poly1305 sealed `SessionPacket` (`version`, `space_id`, `generation`, `key_id`, `expires`, `salt_b64`, `nonce_b64`, `ciphertext_b64`, root `signature`) carrying expiring grants across Space members.
- **`CommitSigningCert` & `CommitAttestation`** — operator- or `SpaceGrant`-attested per-(workspace, epoch) commit-signing certificate (`cert_id`, `space_id`, `workspace`, `epoch`, `holder`, `author`, `commit_public_key`, `issued_at`, `expires_at`, `signer_public_key`, optional `grant`, `signature`) and detached post-quantum `mldsa65-ed25519` commit attestation (`space_id`, `workspace`, `epoch`, `cert_id`, `vcs`, `payload_blake3`, `sshsig_blake3`, optional `commit_id`, `created_at`, `signature` by `commit_public_key`) pairing with the subkey's OpenSSH `SSHSIG` on unattended `git` and `jj` commits.
- **`GitRefLock` & `QuarantineRecord`** — short-lived lock record held during garbage collection and repair, and while an old claim record is replaced, and recovery pointer published when a fenced host preserves orphaned offline edits, both binding `space_id`, `signer_public_key`, optional `grant`, and `signature`. A holder renews the lock by writing a newly signed record with `If-Match`, and releases it by writing one whose `expires_at` is `acquired_at + 1`, also with `If-Match`. A holder that lost the lock therefore cannot remove its successor's, and the next holder replaces the expired record.
- **`QuarantineName` & `QuarantineId`** — `<ws>@epoch-<E>`, the name of the directory of a quarantine, whose epoch counts from 1 and has no leading zeros, and the same with the `IrohEndpointId` of the fenced host. The key of a `QuarantineRecord` follows from the second. `QuarantineInfo` is what [`kleya space quarantine list`](06-ipc-and-daemon.md#single-quarantines) shows of one, and `RestoreReport` what a restore has done with each edited file.
- **`ControlFrame`** — encrypted `kleya/space/1` CBOR peer message (`AnnounceSnapshot`, `AnnounceOpHeads`, `AnnounceCredentials`, or `RevokeCredentials`).
- **`MountSupport`** — what `EnrollInfo` says of the host: `result` (`yes`, `impossible` or `failed`) and a `reason` for the last two. [How it is found out](08-local-copy.md#when-a-copy-is-used).
- **`LocalCopyRecord`** — plaintext `0600` file `<state_dir>/<space>/copy.json` for a [local copy](08-local-copy.md#what-is-on-the-disk), holding `version` (`1`), `space_id`, the absolute `path` of the copy, its random `copy_id`, and the `boot_id` of the kernel under which its files were written. After a restart of the host its files are [not read any more](08-local-copy.md#restarts).
- **`LocalCopyStatus`** — what `Status` says of a local copy: its `path`, its `state`, the workspaces that are still being copied in, those that could not be, files and bytes so far and in all, the end and length of the last pass, the number of problems with the first of them, and the last error. A `CopyProblem` is a `path` with a `reason`: `no-content`, `unsupported-name`, `too-large`, `unreadable`, `other-mount`, `jj`, `changing`, `not-stored-here` or `kept`.

  | `state` | Meaning |
  |---|---|
  | `copying` | No workspace is there yet |
  | `ready` | A workspace is there, and the last pass succeeded |
  | `failing` | A workspace is there, and the last pass failed. Edits may be on the disk only |
  | `failed` | Copying in has failed, and nothing is there |
  | `ending` | Files are being deleted |
  | `kept` | The copy has ended, and files that are not in the store are left |
  | `left` | A daemon has ended without the copy. [The next attach goes on with it](08-local-copy.md#restarts) |
- **`SpaceIpcRequest` & `SpaceIpcResponse`** — versioned local `0600` Unix-socket RPC frames (`caps/spaces/<space>.sock`) exchanged between `kleya space ...` and `kleya-spaced`.
- **`AttachSubkeys`, `ScopedS3Credentials`, `WorkerLockAuthority`, `WorkerRequest`, & `WorkerResponse`** — derived domain subkey bundle (`SpaceDomainKeys` + `root_public_key` + optional `ScopedS3Credentials`) sealed under `ML-KEM-768` during `AttachGrant` and one-shot `kleya-spaced worker` stdio JSON messages for unmounted `init`, `gc`, `verify-commit`, `recover`, `members`, `revoke`, and `rotate-keys`. The `member` of a `WorkerLockAuthority` is no endpoint: it is `COMMAND_MEMBER_TAG` (the 16 bytes `kleya-root-cmd-1`) and 16 random bytes, so that records of the owner's own commands can be told from those of hosts.

---

## Relationships

```text
SpaceManifest 1───* WorkspaceLease 1───1 SnapshotHeader (workspace head)
      │                   │                     │
      ├── 2 SliceRoot ────┼────────────────────▶│ (union-cas & coord heads)
      │                   ├── 0..* CommitSigningCert 1───* CommitAttestation
      │                   │                     │
      │                   │ held by (0..1)      └── references ──* InodeEntry
      │                   ▼                                            │
      ├───────────* PeerPresence (IrohEndpointId)                      ▼
      ├───────────* SpaceGrant (authorizes peer)                   ChunkRef *──* PackletHeader
      ├───────────* OpHeadRecord (active jj op_heads)
      ├───────────* ClaimRecord (files in shared/claims/)
      └───────────* SealedCredentials (generation, expires)
```

---

## Lifecycle: workspace lease and partition fencing

Initial workspace creation (`WorkspaceLeaseManager::create_workspace`, invoked on first `kleya space ws attach`) writes the initial `leases/ws-<ws_mac>.sealed` record with `If-None-Match: "*"` at `epoch = 1`. Subsequent releases (`ws release`, clean `unmount`), re-attachments (`ws attach`), and takeovers (`ws attach --takeover`) never delete the lease object; each transition updates `leases/ws-<ws_mac>.sealed` via `If-Match` and increments `epoch`, preserving `root_snapshot` while unleased and preventing ABA epoch resets.

```text
  (initial ws attach: If-None-Match "*" -> epoch=1)
                      │
                      ▼
        Unleased(holder=none, epoch=E) ◀──(ws release / unmount: If-Match -> E+1)──┐
                      │                                                            │
                      │ ws attach (If-Match -> epoch=E+1)                          │
                      ▼                                                            │
             Active(holder=A, E+1) ────────────────────────────────────────────────┘
                │               │
   network lost │               │ B runs `ws attach --takeover`
   (optimistic) ▼               │ or Kleya confirms A Terminated
         OfflineDirty(A, E+1)   │ (If-Match -> epoch=E+2)
           │          │         ▼
           │          │      Active(holder=B, E+2)
           │          │         ▲
           ▼          └─────────┤ A reconnects, finds remote epoch > E+1:
    Active(A, E+1)              │ 1. Fence local ws read-only & stop child (exit 75)
    (S3 still E+1: flush)       │ 2. Upload chunks + QuarantineRecord
                                │ 3. Track winning epoch snapshot
```

**Lease marks.** Epochs prevent a stale writer from overwriting a newer lease, but a reader needs its own record to notice that the bucket has gone back to an older one, for example after the newest object version was deleted. Each host therefore keeps `LeaseMarks`. A **mark** is the `epoch`, `updated_at` and `root_snapshot` of one lease.

- **Order.** Of two leases or marks, the newer one has the higher `epoch` or, on the same `epoch`, the later `updated_at`. A lease **passes** a mark if it is newer than the mark or equal to it in all three fields. If only the snapshots differ, neither is newer and the lease does not pass. Honest writers never cause that, because each lease is dated later than the one it replaces (see ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records)). Every comparison of a lease with a mark, or of two marks, follows this rule.
- **Written form.** `<epoch>:<updated_at>:<root_snapshot>`. The first two are decimal integers without a sign or leading zeros, with `updated_at` in Unix seconds as the lease stores it. The digest is 64 lowercase hexadecimal characters. Messages print marks only in this form and `--mark` accepts no other: anything else is a usage error (exit `2`) before anything is read.
- A host refuses a stored lease that does not pass its mark. It also refuses to create a workspace, or to treat it as absent, when it holds a mark and the bucket has no lease. The error is `LeaseRolledBack`. Its message prints the mark, inside the command that repairs the workspace from any machine with the root key: `kleya space recover <name> --ws <ws> --mark <mark>`.
- After accepting a lease, the host saves the mark before it uses the lease. If saving fails, the operation fails. After creating, attaching or releasing a lease itself, the host saves the mark as well. A flush saves it only once its commit is confirmed (see [Flush](03-sparse-storage-and-s3.md#flush)). A failure to save after a write is logged, because the write has already happened.
- The file is replaced atomically and flushed to disk. It is bound to `space_id`. A missing file means that this host has no history. A file that is damaged, too large or bound to another Space stops the operation with `Validation`, which names the file. When a Space is attached again, the daemon reads the file again but keeps every mark in memory that is newer, and saves it.
- Before a flush uploads anything, the holder reads the stored lease and compares it with the lease it holds. If the stored one is missing, cannot be accepted or is older, the flush fails with `LeaseRolledBack` or the reason for the refusal. A higher `epoch` fences the holder as usual. A newer lease of the same `epoch`, with the same `holder` and `signer_public_key`, is an earlier flush of this host whose reply was lost; the flush replaces that one. Finding it saves no mark, because nothing has confirmed that its snapshot is complete.
- At `LEASE_MARKS_MAX` entries, a workspace without a mark is refused. Marks are never discarded to make room.
- `kleya-spaced worker` reads the marks but never writes them. Only the daemon that holds `<state_dir>/<space>/lock` writes them.

A host without history, such as a new Node, accepts the lease it finds. Marks protect hosts that have seen the workspace before.

**Root marks.** The same file keeps one mark for each `SliceRoot`: its `seq`, `updated_at` and `root_snapshot`. The order, the refusal and the time of saving are those of lease marks, with `seq` in place of `epoch`. The written form is `<slice>:<seq>:<updated_at>:<root_snapshot>`. A root may have the same `updated_at` as the one it replaces, because `seq` always goes up.

A root that is missing, refused or older than the mark needs no operator while a host still has the data. What a host does that may publish in the shared slices:

| Stored root | Host has a mark | Host has none |
|---|---|---|
| Passes | Merges with it | Merges with it |
| Missing or refused | Merges what it has into a new root, whose `seq` is one above the mark and the stored root. Every chunk that it names is uploaded again | Publishes nothing and reports the reason. If both roots are missing, it writes the first ones with `seq = 1` |

Without a `union-cas` root nobody writes a `coord` root, and a `coord` root without a `union-cas` root stops publication, because refs would name objects that nobody lists. The message has the marks of this host and the command that repairs both, [`kleya space recover <name> --shared`](06-ipc-and-daemon.md#recovery). Before a host writes the first roots it notes that in its local store, so that a crash between the two does not look like a lost root.

A host repairs a root only if the [format](03-sparse-storage-and-s3.md#format-of-the-shared-data) of the Space is not higher than its own. What an outdated host cannot read is newer and not damaged.

A root that replaces a missing or refused one, whether a host or `recover` writes it, sets `repaired_seq` to its own `seq`. Every later root repeats that value, and `previous` begins anew. A host whose last applied `seq` of the slice is lower discards its [bases](02-namespace-and-vcs.md#shared-slices) for that slice before it applies the root. What it has and the root lacks is then published again, and values that differ are merged as if both sides had changed them. Without this, a host would take the older values in a repaired root for deliberate changes.

---

## Required query patterns

| Query | Access path | Where used |
|---|---|---|
| Resolve slice & workspace heads | S3 `GET roots/{union_cas,coord}.sealed` and `leases/ws-<ws_mac>.sealed` (+ ETags cached in `redb`) | `mount`, `ws attach`, `ws release`, flush, [heartbeat](05-loopback-nfs-and-recovery.md#lease-heartbeats-and-offline-limits) |
| Discover active mesh peers | S3 `LIST peers/` + `GET` changed `<endpoint_mac>.sealed` | Startup discovery and background peer refresh |
| Lookup directory entry or inode | Local encrypted `redb` `(slice_root, parent_inode, name)` table | `NFSPROC3_LOOKUP`, `GETATTR`, `READDIRPLUS` (0 ms WAN) |
| Hydrate file byte range | Local upper extent -> local NVMe chunk LRU -> shared chunk flight over ranked peers (`FETCH_CHUNKS`) and S3 (`PackletHeader` offset + `Range GET`) | `NFSPROC3_READ` |
| List claims | S3 `LIST refs/claims/` + `GET` of changed records; announcements only start the check | `shared/claims/` lookups |
| Reconcile `jj` operation heads | S3 `LIST refs/op_heads/` + `GET` of new records, plus local heads that are not published yet; announcements only start the check | `repo/.jj/repo/op_heads/heads/` lookups |
| Show what other hosts contribute | S3 `LIST leases/` + `GET` of changed records and of the snapshots they name; announcements only start the check | `refs/space/` lookups |

---

## Assumptions and open questions

**Assumptions**

- S3 object ETags change on every overwrite and `PUT` with `If-Match` rejects stale ETags with HTTP `412 Precondition Failed`.

**Decisions**

- *Lease marks hold more than the epoch.* **Also store `updated_at` and `root_snapshot`.** One epoch can cover many flushes, so an epoch alone would miss a return to an earlier flush. The snapshot is what `kleya space recover --ws` restores. A mark has all three wherever it is stored, sent or printed, because a machine that is given less cannot tell what the first host refused.
- *Equal times.* **Date each lease later than the one it replaces, and refuse a lease that differs from a mark only in the snapshot.** The store's time has whole seconds, and two flushes can fall into one. Without the first rule, readers could refuse the later flush. Without the second, they could accept the earlier one.
- *Monotonic integer epochs over wall-clock leases.* **Fencing compares `u64` epochs advanced via S3 `If-Match`.** Clock skew across hosts cannot allow a stale writer to overwrite a newer lease holder.
- *Explicit takeover rule.* **Heartbeats notice a takeover and never cause one.** Prevents transient regional network drops from causing unnecessary split-brain quarantines.
- *Roots repeat when they were last repaired.* **`repaired_seq` instead of a flag on one root.** A host that was away sees only the newest root, which may be many publications after the repair.
- *Roots name earlier snapshots.* **`previous` holds `ROOT_HISTORY_MAX` of them.** A host whose write got no answer finds its snapshot there even if others have published since, and does not merge its own change a second time as if another host had made it.
