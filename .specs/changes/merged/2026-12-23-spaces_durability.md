# Change: Durable Spaces edits

**Status:** Merged · **Merged:** 2026-12-25 · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

`kleya-spaced` will upload workspace edits in the background while a Space is mounted, return uploaded files to the evictable cache, and keep its encrypted local store when it stops with data that is not in the bucket. The next mount continues from that store. It will also run the lease heartbeats and `strict` offline limit that the specification already promises, and `kleya space mount` will default to `optimistic`, because an operator's own machine is often offline.

---

## Motivation

Edits are uploaded only by `ws release` and `unmount`; `SNAPSHOT_DEBOUNCE_MS` has no user. Until then they exist only on one host, in a `run-*` directory encrypted under a salt held in memory. A flush now confirms what it stored, and a Space whose grant ends is suspended with its edits. Both protections end with the daemon process:

| Event | Current result |
|---|---|
| Daemon crash, kill or host restart | The salt is lost, and the next start deletes the directory |
| Termination signal, or `unmount --force`, when the flush fails | Error logged, directory deleted |
| `unmount --offline` | Flush skipped, directory deleted |
| Daemon stops while the Space is suspended | Edits discarded |
| Clean unmount | `ws/<ws>/` is stored. `repo/`, `artifacts/` and `shared/` are not, and are deleted |

The last row includes Git objects: a commit made in a workspace and not pushed to a Git remote is lost on a clean unmount. [Publish shared Spaces data between hosts](2026-12-23-spaces_shared_publication.md) covers uploading them. This change stops them being deleted and tells the operator that they exist on one host only.

Edited files also never return their local space while mounted, and every flush uploads all of them again. [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md#assumptions-and-open-questions) already asks whether a flushed, untouched file should become a carried file. This change does that.

Background uploads also need smaller snapshots. A `.snap` lists the whole workspace and contains every file of up to 4 KiB in base64. For 100,000 files from public Rust packages, half of which are that small, it is 113 MiB before compression. `SNAPSHOT_DECOMPRESSED_BYTES_MAX` is 64 MiB, so such a workspace cannot be flushed at all today, and one half that size uploads its small files again with every flush.

The lease protections are incomplete. `LEASE_HEARTBEAT_SECONDS` has no user, so a host learns that its workspace was taken over only when it next flushes. `check_strict_grace` is called only in tests, so `strict` mode, the default, behaves like `optimistic`. `kleya space exec` never stops its child when a workspace is fenced.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`01-domain-model.md`](../../spaces/specs/01-domain-model.md) | Add flush and `exec` limits; lower `INLINE_FILE_BYTES_MAX`; redefine `LEASE_HEARTBEAT_SECONDS` and `LEASE_STRICT_GRACE_SECONDS`; add `LocalStoreRecord` and `DurabilityStatus`; remove the salt from `KeyEnvelope` |
| [`02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md) | State which slices are published |
| [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md) | Keep small files out of snapshots; schedule flushes; carry chunks of modified files; add extent reclamation; keep offline attestations; replace the `k_local` salt rule |
| [`05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | Keep the local store across daemon runs; add stable-storage rules, heartbeats and the `strict` pause; close an edit-loss window in fencing |
| [`06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | Add `ws flush` and `unmount --discard`; redefine `--offline` and `--force`; set the lease mode default for each command; stop `exec` children; extend `Status` |
| [`06-launch-and-connect.md`](../../06-launch-and-connect.md) | Treat a retained store as unconfirmed; name unpublished data when terminating a Node |
| [`07-error-model.md`](../../07-error-model.md) | Describe a paused workspace under exit code `75`; say when a suspended Space can be unmounted |
| [`08-testing.md`](../../08-testing.md) | Add durability and heartbeat coverage |
| [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../../docs/spaces.md), [`docs/cli-reference.md`](../../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) and [`skills/using-kleya/`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `01-domain-model.md` → Identifiers and named limits (Modify)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `INLINE_FILE_BYTES_MAX` | `512` | Files at or below 512 bytes ride inline in `InodeEntry` |
> | `LEASE_HEARTBEAT_SECONDS` | `20` | Interval at which a holder checks each of its stored leases, and limit on one check |
> | `LEASE_STRICT_GRACE_SECONDS` | `120` | Longest time without a successful lease check before a `strict` workspace is paused |
> | `FLUSH_INTERVAL_MIN_SECONDS` | `10` | Minimum gap between the starts of two background flushes of one workspace |
> | `FLUSH_SNAPSHOT_GAP_FACTOR` | `4` | The gap is at least this many times the upload time of the last `.snap` |
> | `FLUSH_INTERVAL_MAX_SECONDS` | `300` | Largest gap that a slow `.snap` upload can cause |
> | `FLUSH_DELAY_MAX_SECONDS` | `30` | Age of the oldest unflushed edit that starts a flush under constant writes |
> | `FLUSH_RETRY_MAX_SECONDS` | `60` | Backoff ceiling after a failed background flush (starts at 1 s) |
> | `RECLAIM_QUIET_SECONDS` | `600` | Time without a change after which the extents of a flushed file are reclaimed |
> | `EXEC_LEASE_POLL_SECONDS` | `2` | Interval at which `kleya space exec` checks its workspace |
> | `EXEC_STOP_GRACE_SECONDS` | `10` | Time between `SIGTERM` and `SIGKILL` for the child of a paused or fenced workspace |

Append to the compile-time assertion list:

> `SNAPSHOT_DEBOUNCE_MS < FLUSH_INTERVAL_MIN_SECONDS * 1_000`, `FLUSH_INTERVAL_MIN_SECONDS < FLUSH_DELAY_MAX_SECONDS`, `FLUSH_DELAY_MAX_SECONDS < FLUSH_INTERVAL_MAX_SECONDS`, `FLUSH_INTERVAL_MAX_SECONDS < FLUSH_COMMIT_SECONDS_MAX` and `3 * LEASE_HEARTBEAT_SECONDS <= LEASE_STRICT_GRACE_SECONDS`.

### `01-domain-model.md` → Entities (Add)

> - **`LocalStoreRecord`** — plaintext `0600` file `store.json` in a host's local store, holding `version`, `space_id`, the random `local_disk_salt_b64` from which `k_local` is derived, and `flushed`. The salt is not secret; the store cannot be opened without `k_local_root`. `flushed` is true only while the store is closed or locked and every workspace edit and commit attestation in it is stored in the bucket, so that a daemon without keys can tell.
> - **`DurabilityStatus`** — one `WorkspaceDurability` for each workspace (flush state, unflushed file and byte counts, last flush time and error), and the `UnpublishedArea` set (`repo`, `artifacts`, `shared`) with data that exists only on this host. A workspace whose only edits are deletions, renames or metadata is `pending` with no unflushed files.

### `01-domain-model.md` → Entities (Modify)

In the `KeyEnvelope` entry, remove the optional `local_disk_salt_b64`. The daemon never receives it, and the salt now belongs to each local store.

### `01-domain-model.md` → Assumptions and open questions (Modify)

In the decision *Explicit takeover rule*, replace "Heartbeats report liveness, never trigger automatic takeover." with "Heartbeats notice a takeover and never cause one."

### `02-namespace-and-vcs.md` → Directory layout and slice routing (Add)

> `kleya-spaced` publishes `ws/<ws>/` except `LocalScratch` paths. Files written under `repo/` (including `repo/.git/worktrees/<ws>/`), `artifacts/` and `shared/` stay on the host that wrote them. What this page and the [outage matrix](../../spaces/specs/05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix) say about replicating these areas takes effect only once something publishes them. The first client write to one of these areas marks it unpublished in the local store, and `kleya space status`, `ws release`, `unmount` and `kleya terminate` name it. Git commits reach other hosts by pushing to a Git remote.

### `03-sparse-storage-and-s3.md` → Chunking, Packlets and at-rest encryption (Modify)

Replace the first two rows of the table with:

> | File size | Representation in `InodeEntry` | Hydration cost |
> |---|---|---|
> | `0..=512` bytes | `Inline { data_b64 }` inside `.snap` | 0 additional fetches after snapshot load |
> | `513..=65_536` bytes | `SingleChunk { blake3 }` | 1 chunk lookup |

In the description of the local `redb` database in item 4, replace "inline `<= 4 KiB` file contents" with "inline file contents".

In item 4, replace the parenthetical describing `local_disk_salt_32b` with:

> (`local_disk_salt_32b` is random per local store and kept in its `LocalStoreRecord`. A stopped store is unreadable without the Space's `k_local_root`, which reaches a daemon only through `AttachGrant` and is never written to disk. A new store always gets a new salt.)

### `03-sparse-storage-and-s3.md` → Flush (Modify)

Insert before the numbered steps:

> **Edits.** An edit is any change to a name, to metadata or to content in the part of `ws/<ws>/` that a snapshot contains. Each NFS operation commits all its changes to names and inodes, and the mark that the workspace has edits, in one `redb` transaction. An edit is **unflushed** until a confirmed commit contains it.
>
> **When.** Each leased workspace with unflushed edits flushes when it has been quiet for `SNAPSHOT_DEBOUNCE_MS` and the gap has passed since its last flush began. Under constant writes it flushes once the oldest unflushed edit reaches `FLUSH_DELAY_MAX_SECONDS` and the gap has passed. One flush runs per workspace at a time. A background flush that fails is repeated with backoff up to `FLUSH_RETRY_MAX_SECONDS`, and the edits stay local. A flush whose tree equals the last confirmed one still checks the lease, but uploads nothing, and commits only if a new lease mode has to be recorded.
>
> **Gap.** The gap is the longest of `FLUSH_INTERVAL_MIN_SECONDS`, the length of the last flush, and `FLUSH_SNAPSHOT_GAP_FACTOR` times the time that uploading its `.snap` took, where the last counts for at most `FLUSH_INTERVAL_MAX_SECONDS`. A larger workspace or a slower connection therefore flushes less often, and listings take about a quarter of the connection at most, unless that limit applies. The gap does not delay `unmount` or `ws release`.
>
> **What it reads.** Names and metadata come from one `redb` read transaction. A file without unflushed content then is stored by the digests it had, without a lock, so a flush never waits for a write that is still hydrating its file. The other files are read afterwards, one at a time. Under the shared inode lock a file is read and chunked, and its new chunks are written, sealed, to a spool in the local store. The lock is released before they are uploaded, so a slow upload does not hold up a writer. Spooled chunks are deleted as soon as they are uploaded. If the volume has no room for the spool, the chunks are uploaded under the lock instead, because a flush is what frees the space that edits take. A file modified since the transaction contributes its newer content, size and times, and stays unflushed. If a file that the flush still has to read is unlinked or replaced meanwhile, its extents are deleted only after the flush ends.
>
> **Beside other work.** The daemon's state lock is not held while building or uploading, so status, signing, `exec` and grant expiry are not delayed. The flush takes it again for the lease update and goes on only if the workspace is still held under the lease it started from. A plain `unmount` and `ws release` wait for a running flush and then flush what is left. `unmount --offline`, the end of the grant and a takeover found by a heartbeat stop it at once, and its copies of the keys are zeroized.

In step 1, replace "Modified files are chunked and uploaded in full" with:

> Modified files are chunked, and chunks outside the carry set are uploaded as soon as they fill a packlet, so memory use does not grow with the amount edited. Once the flush knows that another host has taken the workspace, from the lease check at the start or from an HTTP `412`, the tree for quarantine is built with modified files uploaded in full, because the snapshot that held their other chunks may no longer be protected

Append to step 4:

> The reduced set is written to the local store before the update is sent.

Append to step 5:

> The confirmed lease and the new carry set are written to the local store before any extent is reclaimed.

### `03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

Under **Signing commits offline**, replace "The journal belongs to one run of the daemon, like edits that have not been flushed. If the daemon stops without reaching the store, the waiting attestations are lost, with a warning on `unmount --offline`, and those commits must be signed again." with:

> The journal is part of the local store, which is [retained](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) if the daemon stops while attestations wait. After a long stop they may arrive too late to be accepted, and those commits must be signed again.

### `03-sparse-storage-and-s3.md` → Extent reclamation (Add)

Insert after Flush:

> After a commit is confirmed, each file in it whose `ctime` is unchanged since it was read counts as flushed. Under its exclusive inode lock, `kleya-spaced` checks again that the file exists and is unchanged, and records the stored payload and manifest on the inode. Later flushes use them and do not read or upload the file again.
>
> The file keeps its extents until it has been quiet for `RECLAIM_QUIET_SECONDS`, counted from its `ctime`, so a file that is written repeatedly stays local and writable offline. Then, under the same lock and after the same check, `kleya-spaced` clears `has_upper_extents` in one transaction and deletes the extents. The file's chunks are in the carry set and enter the cache as ordinary evictable entries. A changed file keeps its extents until a later flush. So does a file with a chunk that is not in the packlet index, for example because the index is full. It counts as flushed, but this host could not read it from S3 again.
>
> **Full disk.** When a write finds no space, `kleya-spaced` reclaims flushed files without waiting, oldest change first and without caching their chunks, and then repeats the write once. It skips files whose lock is held, and files with a chunk that is not indexed.
>
> Reads of local extents hold the shared inode lock and look at the inode again under it, so a file cannot be reclaimed under a reader. Unflushed extents never count against `cache_max_gib` and are never evicted. Spooled chunks, and extents to which no inode with `has_upper_extents` refers, are removed when the store is next opened, whatever left them behind.

### `05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Add)

> - **Stable storage.** `WRITE3` honors the requested stability. An `UNSTABLE` write is reported as `UNSTABLE` and may be lost in a power failure until `COMMIT3`; its inode transaction need not be synced. `DATA_SYNC` and `FILE_SYNC` writes, `COMMIT3`, and operations that change names reply after a synced transaction. Before such a transaction commits, every extent written since the last one is synced with its directory, so no synced inode refers to a missing extent. An older extent is removed only once the one that replaces it is synced, so a power failure can lose unstable writes but not stable data. The write verifier changes with each server instance.

### `05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Modify)

On this page, including [Mount access control](../../spaces/specs/05-loopback-nfs-and-recovery.md#mount-access-control), "run directory" becomes "local store". A first attach whose mount fails removes only a store that it created. After step 5 of a completed unmount, the store is deleted or retained as described below, and the daemon exits.

Replace every statement that unflushed edits or waiting commit attestations are discarded or lost with a reference to the paragraph below. These are the `unmount --offline` row, "Edits that are not flushed by then are lost", and under **Suspended Space** "for as long as the daemon runs", "because completing it discards unflushed edits", "A termination signal discards them too" and "they are lost when the daemon exits". A plain `Unmount` of a suspended Space returns `GrantExpired` or `GrantRevoked` only if its `flushed` is false, and no longer whenever it lists leases. If it completes, the stored leases still name this host. Under **Narrower grants**, "with `--force` or `--offline`" becomes "with `unmount --discard`". Insert:

> **Retained store.** Each Space has one local store per host at `<state_dir>/<space>/store/`. A teardown deletes it only if every workspace is flushed and released, no commit attestation is waiting and no area is unpublished, or if the operator gave `--discard`. Otherwise the store is **retained**: its chunk cache is deleted and everything else stays, encrypted. `--offline`, `--force`, a termination signal and the end of a suspended Space all retain it. `LocalScratch` content is no reason to retain a store, but stays in one that is retained.
>
> Starting `kleya-spaced` never deletes a store that can hold edits. `store.json` is the first file written when a store is created and the first one removed when it is deleted. A directory without it, or a store without a root inode, is what an interrupted creation or deletion leaves; it holds no edits and is replaced by the next attach.
>
> **Resuming.** A retained store is a [suspended Space](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) that survives the daemon. While it runs, the daemon keeps its lease list with the last confirmed snapshots, its carry sets and its mountpoint up to date inside the store, so a crash leaves the same state. The next `AttachGrant` for the same `SpaceId` resumes it under the rules for a suspended Space, with one difference. The member signing key exists only in memory, so the store keeps the old public key. Before the daemon writes a lease under a new key or epoch, it records both in the store, so its own lease is never taken for another host's after a crash.
>
> | Stored lease | Result of the resume |
> |---|---|
> | Names this endpoint, with a recorded epoch and key | Attached again at the next epoch without hydrating it; the carry set stays |
> | Released, with a recorded key and the epoch after a recorded one | The same, as for a release whose reply was lost |
> | Any other lease with a higher epoch | A workspace with unflushed edits goes to quarantine. One without them leaves the lease list, and attaching it again hydrates the stored snapshot |
> | Missing, refused or older | The next flush fails as it does without a restart, and the edits stay in the store |
>
> `repo/`, `artifacts/` and `shared/` keep their local content in every case.
>
> **Quarantine and crashes.** Once a `QuarantineRecord` is confirmed, the daemon notes that in the store before it replaces the local tree. After a crash it only finishes adopting the winning snapshot. It never captures the tree again, because a half-replaced tree would overwrite the good quarantine. Replacing a tree also deletes the inodes and extents of the old one.
>
> **A store that cannot be used.** A store that belongs to another Space, has another `version` or fails verification is left untouched: the mount fails and names the path.
>
> **Without a grant.** A daemon that starts with a retained store has no key for it. It registers with `kleyad` and answers `Status` without workspaces, peers or anything else that it would need the key for. A plain `Unmount` returns `GrantExpired` unless `flushed` is true. A daemon that ends with a retained store exits with a failure status. On a Node, `Restart=on-failure` in its unit then starts it again, so the Node can still say that it holds the store. Nothing restarts it on a workstation.

### `05-loopback-nfs-and-recovery.md` → Lease heartbeats and offline limits (Add)

Insert before the degradation matrix:

> Every `LEASE_HEARTBEAT_SECONDS` a daemon reads each lease it holds with a conditional `GET` on the ETag it knows. An unchanged lease is one small request and writes nothing. A changed one is read again as a signed record and judged as a flush judges it. An update or release by this daemon itself, such as that of a running flush, counts as unchanged. A flush that commits within the interval counts as the check. A verified lease with a higher epoch from anyone else starts fencing at once, so a takeover is noticed even in an idle workspace. A lease that is missing or cannot be accepted is reported as for a flush, changes nothing and is not a successful check.
>
> A check that cannot reach the store within `LEASE_HEARTBEAT_SECONDS` marks the daemon offline, and the next one that does marks it online. A daemon without leases takes this from its reads of the access record. Exclusive creates and renames in `shared/` fail closed while it is offline.
>
> In `strict` mode a workspace is **paused** once `LEASE_STRICT_GRACE_SECONDS` pass without a successful check or flush. The daemon first asks the kernel to write back the mount's dirty pages, for at most `OS_UNMOUNT_TIMEOUT_SECONDS`; then writes return `NFS3ERR_ROFS`. Edits already made are kept. A check that finds the lease unchanged makes the workspace writable again without a new attach.
>
> Elapsed time is the greater of the monotonic and wall-clock differences, so time asleep counts. When a host wakes past the limit, the daemon checks at once and holds writes with `NFS3ERR_JUKEBOX` for up to `COLD_READ_JUKEBOX_SECONDS` before pausing, so a laptop that wakes online continues without interruption.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

In the first row, change the label to "`optimistic` mode, the default of `kleya space mount`", and replace the recovery text for an advanced epoch with:

> If `epoch` advanced, ask the kernel to write back, make local `ws/<ws>/` read-only, stop its `kleya space exec` child with exit code `75`, capture the tree again if anything changed since the last capture, upload it, publish and confirm its `QuarantineRecord` at `ws/.quarantine/<ws>@epoch-<old>/`, and only then adopt the winning epoch snapshot

In the `strict` row, change the label to "`strict` mode, the default on Nodes", and replace the recovery text with:

> Same epoch check as `optimistic`; if the lease is unchanged, the workspace resumes by itself and flushes

Add a row:

> | Daemon crash, kill or host restart with unflushed edits | Mount unavailable; the local store is retained | The next mount resumes it, after the old mount has been removed if the system still lists it; each workspace continues or is quarantined |

Replace the first sentence below the table with:

> A quarantine tree always contains every file the fenced host modified since its last confirmed flush, because those files are uploaded in full.

The rest of that paragraph then also covers files that were flushed and [reclaimed](../../spaces/specs/03-sparse-storage-and-s3.md#flush): the winning holder started from the snapshot that contains them.

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

> ```text
> kleya space unmount <name> [--force] [--offline] [--discard [--yes]]
> kleya space ws flush <name> <ws>
> ```
>
> `ws flush` first asks the kernel to write back the mount's dirty pages, as an unmount does, and returns once every edit made before the call is stored and confirmed. `ws release` asks for the same before it flushes. Ctrl-C ends the wait and not the flush.
>
> **Default lease mode.** `kleya space mount` defaults to `optimistic`: it runs on an operator's own machine, which may sleep or lose its network, and it keeps its workspace writable while offline. `kleya space attach --node` and `kleya launch --space` default to `strict`, because a Node that loses its network is usually about to be replaced. `kleya node harness --space` has no `--lease-mode`: it leaves a workspace that the Node holds in its mode, and attaches any other as `strict`. `kleya space ws attach` without `--lease-mode` uses the mode with which the Space was last mounted or attached on that host. `--lease-mode` overrides each default, for example `optimistic` for a Node with an unreliable connection.
>
> `--offline` and `--force` change how a Space is unmounted, never whether edits are kept. When a store is retained, `unmount` says so on stderr, names the unflushed workspaces and unpublished areas, and exits `0`. A plain `unmount` still fails, and changes nothing more, when a flush cannot be confirmed.
>
> `--discard` deletes the store even if something in it is not stored. An attached Space goes through the usual teardown first: the flush is tried unless `--offline` is given, a failed flush does not stop the command, and a busy mountpoint still does without `--force`. The command first asks for confirmation, naming the Space and what would be lost, or saying that the contents cannot be listed if the daemon has no key for the store. The question defaults to no; declining, or having no terminal without `--yes`, exits `10` and changes nothing. `--discard` also deletes a store left by an earlier run, for which `kleya` starts the daemon if necessary. It is the only option that deletes one, and `kleya terminate` never sends it. `ws release` warns when `repo/` is unpublished, because another host attaching the workspace will not have its local commits.
>
> `kleya space status` shows each workspace as `clean`, `pending`, `flushing`, `failing`, `paused`, `fenced` or `suspended`, with unflushed counts and the last flush. A workspace stays `fenced` until it is attached again. If the Space is not attached, it reports a retained store and, from `store.json`, whether that may hold unflushed edits. This needs no running daemon.
>
> `kleya space exec` checks its workspace every `EXEC_LEASE_POLL_SECONDS`. When the workspace is paused or fenced, it sends the child `SIGTERM`, then `SIGKILL` after `EXEC_STOP_GRACE_SECONDS`, and exits `75`. It leaves the child running if the daemon cannot be reached, because a daemon restart does not mean the lease was lost.

### `06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Modify)

In the mounted daemon bullet, replace "before cleaning stale `run-*` directories, opening the encrypted `redb` database, encrypted NVMe cache and upper store, the owner-only NFSv3 endpoint" with "before opening the owner-only NFSv3 endpoint". Insert before "Running `kleya space mount` (or `kleya space attach --node`) again resumes a suspended Space":

> The grant gives the key for the encrypted local store (`redb` database, NVMe cache and upper store), which the daemon then opens if it was [retained](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) and creates otherwise.

### `06-launch-and-connect.md` → Terminate (Modify)

In step 2, replace "A completed unmount confirms that the Space's edits are stored and its leases released." with:

> A completed unmount confirms that the Space's edits are stored and, if its grant was live, its leases released. A Space without a live grant that may hold unflushed edits, for example after a crash or a restart of the Node, refuses this unmount and is unconfirmed until it is attached again and flushed. An unmount that leaves only unpublished `repo/`, `artifacts/` or `shared/` data confirms the Space. `kleya` names that data on stderr before it goes on, since it is lost with the Node. If the daemon has no key and cannot list it, `kleya` says that there may be some.

In the decision *Unmount Spaces before termination*, replace "A forced unmount would discard edits before the operator has decided." with "A forced unmount would cut off programs that use the mount before the operator has decided."

### `07-error-model.md` → Exit-code mapping (Modify)

In the row for `75`, replace "local edits were quarantined if dirty and the supervised child was stopped" with:

> the supervised child was stopped. After a takeover, unflushed edits are quarantined; at the `strict` limit they stay in the local store

In the paragraph on mount and unmount commands, replace "Unmounting a suspended Space that still holds leases" with:

> Unmounting a suspended Space or a retained store that may hold unflushed edits

### `08-testing.md` → Regression coverage (Add)

> - Verify Spaces durability: edits survive `SIGKILL`, `unmount --offline`, a forced unmount with a failing flush, and a stop while suspended; a resumed workspace continues when its lease is its own and is quarantined when it was taken; edits made during a flush or a fence are not lost; reclaimed files read back identically; a flushed file is reclaimed after `RECLAIM_QUIET_SECONDS` and not one second before, a change starts the wait again, and a full disk ends it; files of 512 bytes are inline and files of 513 bytes are not, a packlet full of the latter can be read back, and a workspace of 100,000 files flushes; the gap grows with the upload time of the `.snap` up to its limit, and `ws release` does not wait for it; a file whose chunks are not indexed keeps its extents; a flush on a full volume completes; a crash at every step of a flush, a rename, an adoption, a re-attach, and the creation or deletion of a store leaves a store that resumes and an intact quarantine; a grant that ends during a flush leaves no key behind; synced data survives a file layer that drops unsynced writes; `repo/` survives a clean unmount and remount on the same host; and `kleya terminate` treats a Node whose daemon crashed or restarted with unflushed edits as unconfirmed.
> - Verify lease heartbeats: an idle host is fenced after a takeover; a heartbeat during a long flush does not repeat it; `strict` pauses at the limit and not one second before, resumes when the lease is unchanged, and counts time asleep; `optimistic` never pauses; a paused or fenced workspace stops its `exec` child with exit code `75`; and each command applies its own default lease mode.

---

## Type changes

Existing variants of `SpaceIpcRequest` and `SpaceIpcResponse` not shown are unchanged. `KeyEnvelope` loses `local_disk_salt_b64`. An inline payload of `InodeEntry` holds at most 684 base64 characters; the other properties of `InodeEntry` are unchanged and omitted here. In the `ws-attach` request, `mode` is no longer required. In the `status` response, `store_retained` is required and is true whenever the Space is not attached. A daemon that has a retained store and has had no grant since it started answers with `mounted = false`, an empty `leased_workspaces`, `online_peers = 0`, and neither `durability` nor the `hydration` of the [hydration change](2026-12-23-spaces_hydration.md). In every other state both are present. In `unmounted`, `durability` is absent only if the daemon never had a key for the store.

```json
{
  "$comment": "Fragment for 2026-12-23-spaces_durability. Folds into spaces canonical-types.schema.json on merge.",
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "InodeEntry": {
      "properties": {
        "payload": {
          "oneOf": [
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "data_b64"],
              "properties": {
                "kind": { "const": "inline" },
                "data_b64": { "type": "string", "maxLength": 684 }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "blake3"],
              "properties": {
                "kind": { "const": "single-chunk" },
                "blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "manifest_blake3"],
              "properties": {
                "kind": { "const": "chunked" },
                "manifest_blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "target"],
              "properties": {
                "kind": { "const": "symlink" },
                "target": { "type": "string", "minLength": 1 }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "children_blake3"],
              "properties": {
                "kind": { "const": "dir" },
                "children_blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            }
          ]
        }
      }
    },
    "LocalStoreRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "local_disk_salt_b64", "flushed"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "local_disk_salt_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
        "flushed": { "type": "boolean" }
      }
    },
    "UnpublishedArea": { "enum": ["repo", "artifacts", "shared"] },
    "WorkspaceDurability": {
      "type": "object",
      "additionalProperties": false,
      "required": ["workspace", "state", "unflushed_files", "unflushed_bytes"],
      "properties": {
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "state": {
          "enum": ["clean", "pending", "flushing", "failing", "paused", "fenced", "suspended"]
        },
        "unflushed_files": { "type": "integer", "minimum": 0 },
        "unflushed_bytes": { "type": "integer", "minimum": 0 },
        "last_flush_at": { "type": "integer", "minimum": 0 },
        "last_error": { "type": "string", "minLength": 1 }
      }
    },
    "DurabilityStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["workspaces", "unpublished_areas"],
      "properties": {
        "workspaces": { "type": "array", "items": { "$ref": "#/$defs/WorkspaceDurability" } },
        "unpublished_areas": {
          "type": "array",
          "uniqueItems": true,
          "items": { "$ref": "#/$defs/UnpublishedArea" }
        }
      }
    },
    "SpaceIpcRequest": {
      "$comment": "Replace the unmount variant and add ws-flush.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "force", "offline", "discard"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "unmount" },
            "force": { "type": "boolean" },
            "offline": { "type": "boolean" },
            "discard": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "workspace"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "ws-flush" },
            "workspace": { "$ref": "#/$defs/WorkspaceName" }
          }
        }
      ]
    },
    "SpaceIpcResponse": {
      "$comment": "Add unmounted, which answers unmount in place of ok. Also add to the status variant a required boolean store_retained and an optional durability (DurabilityStatus).",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "store_retained"],
          "properties": {
            "kind": { "const": "unmounted" },
            "store_retained": { "type": "boolean" },
            "durability": { "$ref": "#/$defs/DurabilityStatus" }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

Step 1 of [Parallel, adaptive and configurable Spaces hydration](2026-12-23-spaces_hydration.md#implementation-notes) comes first: flushing and reclamation need the per-inode lock, with shared and exclusive modes. The lower inline limit in step 4 also needs its step 4, parallel chunks. The rest of that change can land before or after this one. Then deliver in this order.

1. **Keep the store.** This is the urgent step and does not depend on the rest. Write the salt of `create_attached` (`crates/space-daemon/src/service/attach.rs:369`) to `store.json` and use one `store/` directory. Make `close_attached` and `discard` (`service/teardown.rs`) follow the retention rule, and remove `cleanup_stale_run_dirs` (`run.rs:126`). Clear `flushed` durably before the store is opened. Mark edits and unpublished areas in `redb`, which first needs one transaction per NFS operation: `rename` (`crates/space-nfs/src/vfs.rs:1828`) removes the old name and adds the new one in separate transactions, so a crash between them loses the file. Seed `ctime` from the newest stored value, because `next_monotonic_ns` starts from the wall clock (`storage.rs:224`). Add `--discard` and the `unmounted` response, and accept it wherever `ok` answers an unmount today: `cap.rs:496`, `space.rs:214` and `:357`, and `read_unmount_answer` (`space.rs:1211`) in `crates/kleya-cli/src/`. `explain_failed_unmount` (`service.rs:450`) must no longer advise `--force` to discard edits. Until step 7, edits survive a process crash but not a power failure.
2. **Resume it after a restart.** Store the fields of `SuspendedSpace` (`service/state.rs`) that `resume` (`service/attach.rs:389`) needs, and let the daemon start in that state. `check_held` and `is_taken` (`crates/space-core/src/leases.rs:262` and `:280`) identify the daemon's own lease by its current signing key; give them the recorded public keys too. `reattach` (`leases.rs:518`) already attaches without hydrating, but asserts that the lease was released; extend it to one that still names this host. No code enables `kleya-spaced@<space>.service`, although [`04-supervision-and-updates.md`](../../core/specs/04-supervision-and-updates.md) says that it is enabled for each mounted Space: `kleya cap enable` sends only the instance `default` (`cap.rs:448`). Enable it from `attach_remote_space` (`space.rs:1016`). Otherwise a Node that restarts does not start the daemon, its `kleyad` answers `not-found`, and `kleya terminate` takes that for a Space with nothing to lose.
3. **Fence first.** `apply_fenced_quarantine` (`service.rs:871`) makes the workspace read-only only after the captured tree has been uploaded, then replaces the local tree. Edits written in between while mounted are lost. It also ignores a failure to adopt the winning snapshot, and `clear_dir_contents` (`vfs.rs:417`) leaves the old inodes and extents behind. Note the confirmed quarantine in the store. Ship this step together with step 2, because a resumed adoption could otherwise overwrite a quarantine.
4. **Background flush.** Split `try_flush` (`service.rs:721`) into capture, upload and commit so that the state lock is not held during uploads, and make it cancellable. Stream chunks in `build_and_upload_workspace_snapshot` (`snapshot_sync.rs:252`), which holds the content of every edited file in memory. Index a new packlet from the header already in hand instead of reading it back, and do not fail a flush because the packlet index is full (`PACKLET_INDEX_ENTRIES_MAX`); step 5 then keeps the extents. `ContentStore::publish_snapshot` (`content.rs:79`) stops accepting snapshots after 64 MiB in total; keep the newest per workspace instead. Lower `INLINE_FILE_BYTES_MAX` and `INLINE_FILE_B64_MAX` (`crates/space-core/src/limits.rs:60`) only once chunks are fetched in parallel, because small files then need a fetch when first read. Snapshots with larger inline files are refused afterwards, so ship it in a release that requires Spaces to be created again, like the salt. Until then, a workspace whose listing exceeds 64 MiB still cannot be flushed.
5. **Carry and reclaim.** Skip carried chunks of modified files, record the payload of confirmed files, and convert them back to remote payloads once they have been quiet. `ctime_ns` is strictly monotonic, across restarts since step 1, so it serves as the change marker. Extend the order-exploring tests in `crates/space-daemon/tests/collection/` with background flushes, reclamation and restarts.
6. **Heartbeats and strict mode.** Use `ObjectStore::get_if_changed`, and call `set_online` (`crates/space-nfs/src/vfs.rs:265`) from the result. Track the pause separately from `fence_workspace` (`vfs.rs:248`), so that a paused workspace can resume but a superseded one cannot, and keep the `fenced` state after the lease has left the list. `run_space_exec` (`crates/kleya-cli/src/space.rs:738`) only waits for its child; add the state check. Change the default of `Mount` in `clap_args.rs`, and make the mode of `WsAttach` optional so that the daemon can apply the Space's own. `kleya node harness` passes `strict` today (`crates/kleya-cli/src/node.rs:641`); let it send no mode in `AttachGrant`, which already means this. This step needs step 3 and can otherwise ship before steps 4 and 5.
7. **Stable storage.** The server ignores the requested stability and always answers `FILE_SYNC` (`crates/space-nfs/src/server.rs:588`), `COMMIT` syncs nothing (`server.rs:920`), and `atomic_write` (`storage.rs:145`) never syncs.

Test crash paths with a real child process and `SIGKILL`, not a dropped future. `SIGKILL` does not lose unsynced writes, so step 7 needs a file layer that does. Add boundary tests for each new limit.

---

## What was built differently

- **Step 4.** There is no spool. A flush pins the extents that it reads, so a program that writes to such a file gets new ones and does not wait, and no second copy is needed. The gap also counts repeated attempts after a slow `.snap`.
- **Step 4 and D1.** The snapshot is divided into [parts](../../spaces/specs/03-sparse-storage-and-s3.md#snapshots-in-parts), so that other hosts need not read the list of the files, and parts of the contribution that have not changed are not stored again. The list of the files is one part, which a flush stores in full when a file has changed.
- **Step 4 and D8.** `INLINE_FILE_BYTES_MAX` is 1,024 and not 512.
- **Step 5.** A quarantine refers to the chunks of reclaimed files in the last snapshot and does not upload them again. Nothing is reclaimed on a host whose rules never read from S3.
- **Step 1.** The chunk cache is deleted only when the daemon ends in order, and never the chunks that only it has.
- **Step 3.** The note about a quarantine and the replacement of the tree are one transaction. A quarantine is an unpublished area of its own, which keeps the store.
- **Step 6.** Before a `strict` workspace is paused, it gets one last check with short attempts.
- **Step 7.** After a sync has failed, nothing counts as stored until the store is opened again.
- **End of a grant.** The kernel hands over what programs have written from two minutes before the end, and has 45 seconds after it instead of 10. In that time no file can be read. What was refused or did not arrive is reported.
- **Forced unmounts.** On Linux, `umount -f -l` alone could leave a writing program, and every `sync` on the host, waiting for good. The calls of the mount are now ended first.

Reviews of the finished code found cases in which edits could be lost without a message. These were corrected before release, each with a test unless noted:

- Two requests that met at the end of a grant could force the unmount at once, before the kernel had handed over its writes.
- A write that the server refused at that time was forgotten if the request that heard of it had been given up. One variant of this has no test.
- A paused `strict` workspace took writes again after the end of the grant.

**Not tested:** power failures and waking from sleep on macOS, recorded sessions of agents, a local NVMe disk, and Tigris, Ceph or SSE-KMS as the store. The experiments name the details. On macOS, a program that has a file open while its workspace is released can still lose what it [has not synced](../../spaces/specs/05-loopback-nfs-and-recovery.md#assumptions-and-open-questions).

---

## Experiments

**Results** were added on 2026-12-25. *Shared machine* means a Linux server (x86_64, 32 or 64 cores, Amazon Linux 2023) on which other builds ran at the same time, so its times are upper limits rather than what a quiet machine gives. *Simulated* means a paused clock: the connection counts and the processor takes no time. Where the shipped rules differ from this document, the [canonical pages](../../spaces/README.md) apply.

Each experiment tests something that this change relies on and that nobody has measured. It states a premise, an objective that is either achieved or not, and what follows in each case. Run it before the step that it names. Then record the date, the environment and the measurements under it, and change the spec as the result requires. If a result falls between the cases, the objective is not achieved. **Basis** says where each threshold comes from: a *rule* that allows no failure, a *calculation* from the design, a *measurement*, or a *choice* about what users should accept. Change a threshold before its experiment runs, not after.

Latencies are judged at the 99th percentile, from at least 1,000 samples. Success rates are judged at 99 %: 300 passes without a failure show that with 95 % confidence. Measurements marked 2026-12-23 were made on one Apple laptop and on the history of this repository, so they show the order of magnitude and are repeated in the experiment.

### D1. Cost of whole-tree snapshots

- **Before:** step 4.
- **Premise:** With small files outside the listing and a gap that follows its upload time, a `.snap` that holds the whole tree is affordable, while `gc` keeps everything for 24 hours.
- **Objective:** In 8 hours of recorded agent work at 20 Mbit/s upstream, in workspaces of 10,000 and of 100,000 files, flushes have a 99th percentile of at most 10 seconds, and the oldest edit in a flush is at most 45 seconds old when it is confirmed, also at the 99th percentile.
- **Basis:** Measurement (2026-12-23): the listing of 100,000 files from public Rust packages is 19 MiB, or 7 MB compressed, with a limit of 512 bytes. With 4 KiB it was 113 MiB and 23 MB. 7 MB take 3 seconds to upload, so the gap is about 12 seconds. Calculation for the age: 30 seconds under constant writes, 10 for the flush and 5 in reserve.
- **Method:** Replay the recorded writes against a local store with shaped bandwidth. Then replay constant writes, the worst case. Count objects, bytes and flushes, and report the bytes kept for 24 hours. Assert that listings take at most a quarter of the connection; that is a test of the code, not of the design.
- **Achieved:** Keep the limits.
- **Not achieved:** Store directory listings as separate objects, so that only changed ones upload, and propose that as its own change before step 4 ships. If only the larger workspace fails, the smaller one can ship first with its limit documented.
- **Result:** **Achieved in simulated time and in short runs in real time. With the real programs and 100,000 files in a Git worktree, achieved only with the tolerance decided below.** Measured on 2026-12-24 with synthetic edits, because no recorded sessions were available: *constant* changes one file every 200 ms, *session* changes 1 to 5 files every 20 to 40 seconds and 200 files every tenth time. 20 Mbit/s up, a round trip of 50 ms, a store in memory. The gap between flushes leaves fewer than the 1,000 samples that a 99th percentile should have.

  | Files | Edits | Simulated | Flushes | Flush, 99th percentile | Oldest edit, 99th percentile | Listings' share |
  |---|---|---|---|---|---|---|
  | 10,000 | constant | 8 h | 951 | 1.07 s | 31.1 s | 1.2 % |
  | 10,000 | session | 8 h | 963 | 1.08 s | 1.5 s | 1.1 % |
  | 100,000 | constant | 2 h | 237 | 4.14 s | 34.2 s | 11.2 % |
  | 100,000 | session | 8 h | 963 | 4.11 s | 4.5 s | 11.3 % |

  In real time on a quiet machine with 32 cores (2026-12-25, three runs for each row, with nothing else on it, before snapshots were divided into parts):

  | Files | Edits | Real time | Flushes | Slowest flush | Oldest edit | Listings' share |
  |---|---|---|---|---|---|---|
  | 10,000 | constant | 3 × 10 min | 57 | 1.29 s | 31.4 s | 1.2 % |
  | 10,000 | session | 3 × 10 min | 60 | 1.19 s | 10.0 s | 1.3 % |
  | 100,000 | constant | 3 × 15 min | 87 | 6.27 s | 36.3 s | 12.0 % |
  | 100,000 | session | 3 × 15 min | 90 | 6.20 s | 6.8 s | 12.5 % |

  All 12 runs met both goals. With snapshots in parts, one more run of 15 minutes for each kind of edits with 100,000 files met them too: the slowest flush took 6.35 and 6.29 seconds, about 0.1 more than before, because it stores two objects one after the other instead of one. These are too few flushes for a 99th percentile, so the table has the slowest. On the shared machine, seven runs of an hour each had given 3.0 to 51 seconds for the flush, and only one met the goal of 10. The oldest edit was 5.1 to 75.5 seconds old there, and four met the goal of 45. The quiet runs suggest that the load caused this.

  *With the real programs (2026-12-25):* one agent committed every 3 seconds in a Git worktree of 100,000 files, through the kernel mount, with a real S3 bucket nearby and a connection limited to 20 Mbit/s, without the round trip of 50 ms. The slowest of 27 flushes took **10.07 seconds, which misses the goal of 10**. With snapshots in parts it was 10.09 seconds, also of 27. A commit waited at most 30.3 seconds for a flush to begin, so the oldest edit was at most about 40 seconds old by calculation. Listings took 24 % of the connection. These two goals were met. The list of all files has 17.5 MB there, twice as much as in the runs above, because of longer names and the state of the worktree. Uploading it takes 7.5 seconds, and each flush with a changed file stores it again.

  *Decision (2026-12-25, after the measurement):* the owner accepts a tolerance of 10 % on the 10 seconds on a connection of 20 Mbit/s, so up to 11 seconds. Both runs are within it. The goal itself and all limits in the code stay as they are. **Not run:** recorded sessions, and 8 hours in real time.

### D2. Length of the quiet period

- **Before:** release of step 5.
- **Premise:** `RECLAIM_QUIET_SECONDS` at 600 keeps files that are still in use local without holding much space.
- **Objective:** In the sessions of D1, the 99th percentile of the delay that hydration adds to a write is at most 250 ms, counting writes without any as zero, and extents that wait for reclamation take at most 2 GiB in 99 % of samples taken each minute.
- **Basis:** Calculation for the delay: it is the objective of H8, because a write to a reclaimed file is a first write. Choice for space: 2 GiB is a tenth of the default cache. The sessions recorded so far hold only 12 repeated edits, too few for a percentile.
- **Method:** Record at least 1,000 repeated edits. Replay with 0, 60, 600 and 3,600 seconds at 100 Mbit/s. Record bytes hydrated again and space held.
- **Achieved:** Keep 600 seconds.
- **Not achieved:** Take the shortest period that meets both parts. If none does, apply the wait only to files larger than one chunk, and repeat.
- **Result:** **Achieved with synthetic sessions, so 600 seconds were kept.** Simulated on 2026-12-24 over 8 hours with 10,000 files and more than 21,000 repeated edits at 100 Mbit/s. With the default cache no write waited (99th percentile 0 ms). With a cache of 1 MiB, the worst case, the 99th percentile was 55 ms, and 600 seconds saved about two thirds of what is otherwise fetched again. The files take 117 MiB in all, so the limit of 2 GiB is shown only for a workspace of that size. **Not run:** recorded sessions.

### D3. Cost of synced writes

- **Before:** step 7.
- **Premise:** Honoring the stability that a client asks for, with one `redb` transaction for each NFS operation, does not slow down normal work much.
- **Objective:** On macOS and Linux, `COMMIT3` and synced `WRITE3` calls have a 99th percentile of at most 20 ms, and `UNSTABLE` writes of at most 2 ms. `git checkout` of 10,000 files, a clean `cargo build` and `npm install` each take at most twice as long as before step 1, in the slowest of 10 runs.
- **Basis:** Measurement (2026-12-23): a write that syncs a file, its directory and a database takes 6 ms at the median and 13 ms at the 99th percentile. The rest is for NFS. Choice: twice the time for a checkout. For 10,000 files, such syncs one after another take about 63 seconds, so without grouping this part is **expected to fail**.
- **Method:** Measure on local NVMe before step 1, after step 1 and after step 7. Count syncs and transactions.
- **Achieved:** Ship step 7 as written.
- **Not achieved:** Commit the operations that arrive within a few milliseconds in one transaction, and reply to all of them after it. If synced writes are still too slow, keep the correct replies and document the cost. Do not go back to claiming `FILE_SYNC` for data that is not synced.
- **Result:** **Achieved for the workloads, missed for the latency with 8 clients.** Measured on 2026-12-24 on the shared machine, with the store on a network volume (XFS). Slowest of 10 runs, compared with the version before step 1: `git checkout` of 10,000 files 0.83 times, clean `cargo build` 0.74 times, `npm install` 0.53 times. Compared with the version just before step 7, a checkout takes 1.65 times as long at the median, because its changes come one after another and each waits for the disk.

  | 99th percentile | Goal | 1 client | 8 clients |
  |---|---|---|---|
  | `UNSTABLE` write, 64 KiB | 2 ms | 0.6 ms | 53.6 ms |
  | Synced write, 4 KiB and 64 KiB | 20 ms | 11.2 and 11.1 ms | 41.7 and 31.8 ms |
  | `COMMIT3` after 1 write | 20 ms | 15.5 ms | 30.7 ms |
  | `COMMIT3` after 16 writes | 20 ms | 26.4 ms | 69.9 ms |

  As the plan says, calls that arrive together share one sync (255 syncs for 2,000 calls), the replies stayed correct, and the cost is documented. **Not run:** local NVMe and macOS.

### D4. What a sync guarantees

- **Before:** step 7.
- **Premise:** Extents, directories and `redb` commits that were synced survive a power failure on APFS, ext4 and XFS.
- **Objective:** In 1,000 simulated power failures at random points on Linux and 300 forced stops of a macOS virtual machine, no write that was acknowledged as stable is lost, and every store opens.
- **Basis:** Rule: no acknowledged data may be lost. The numbers of runs are a choice; 1,000 runs without a failure limit the failure rate to about 0.3 %, and 300 to 1 %.
- **Method:** On Linux, record block writes and replay every prefix that respects flushes. On macOS, check that each sync reaches the drive (`F_FULLFSYNC`), then stop a virtual machine by force while it writes.
- **Achieved:** Document that stable writes survive a power failure.
- **Not achieved:** Correct the order or the kind of sync that failed, and repeat. If a file system cannot give the guarantee, name it in the documentation.
- **Result:** **Achieved on Linux, not run on macOS.** On 2026-12-24 the block writes were recorded and replayed up to 1,000 random points for each file system. The first run failed: a store could not be opened, because `redb` notes the new length of its file in the same sync that makes the length durable. The database file now syncs its length first. After that:

  | File system | Failures | of these with lost writes | Stable changes looked for | Lost | Stores that did not open |
  |---|---|---|---|---|---|
  | XFS | 1,000 | 611 | 187,246 | 0 | 0 |
  | ext4 | 1,000 | 781 | 183,730 | 0 | 0 |

  **Not run:** the 300 forced stops of a macOS virtual machine. The documentation says so.

### D5. Waking from sleep

- **Before:** release of step 6.
- **Premise:** The greater of the monotonic and wall-clock differences shows time asleep on both systems, and a host is back online within `COLD_READ_JUKEBOX_SECONDS` of waking.
- **Objective:** In 300 cycles of 3 minutes asleep, longer than `LEASE_STRICT_GRACE_SECONDS`, on a MacBook and on a Linux laptop on Wi-Fi, the 99th percentile of the time from waking to the first successful lease check is at most 5 seconds. No write to a `strict` workspace is accepted before that check.
- **Basis:** Calculation: the 5 seconds are the hold in this change, and 300 cycles are what 99 % needs. Nothing was measured, and joining a Wi-Fi network can take longer, so the hold may have to grow.
- **Method:** Schedule sleep and waking by script. Log both clocks, the time of the first successful request and the result of each write. Add 10 cycles of an hour, because clocks and networks can behave differently then.
- **Achieved:** Keep the hold of 5 seconds.
- **Not achieved:** Give the hold a limit of its own at the 99th percentile measured, up to 30 seconds. If a clock misses the time asleep, use the sleep and wake notifications of that system.
- **Result:** **Not run.** No laptop was available. The rule for elapsed time is tested with injected monotonic and wall clocks only, and the hold stays at 5 seconds. How soon a laptop on Wi-Fi is online again is unknown.

### D6. Store behavior for conditional requests

- **Before:** step 6, and shared publication step 3.
- **Premise:** Every supported kind of store answers conditional requests as the specs require.
- **Objective:** On AWS S3, Cloudflare R2 and MinIO, 1,000 of 1,000 rounds pass each check: a `GET` with a matching ETag returns `304` with a usable `Date`; of 20 concurrent `PUT`s with one `If-Match`, or with `If-None-Match: "*"`, exactly one succeeds; and a read after a successful `PUT` returns the new object.
- **Basis:** Rule: leases, roots and claims are unsafe if two writers can succeed. 1,000 rounds limit the failure rate to about 0.3 %.
- **Method:** Write the checks as an ignored test that takes a bucket from the environment. Run it on MinIO in a container first. A run against a real bucket creates billed resources and needs the owner's approval first.
- **Achieved:** List the stores as tested in the documentation.
- **Not achieved:** Refuse a store that fails a check for writes at `kleya space init`, because leases, roots and claims depend on it. If only `304` or its `Date` is missing, read the lease in full at each heartbeat for that store.
- **Result:** **Achieved.** On 2026-12-23, 1,000 of 1,000 rounds passed each check on MinIO (RELEASE.2026-12-21), AWS S3 and Cloudflare R2. All writers were in one process. The three are documented as tested. **Not run:** Tigris, Ceph, and buckets with SSE-KMS or versioning.

### D7. An agent in a fenced workspace

- **Before:** release of step 6.
- **Premise:** An agent started with `kleya node harness` notices by itself that its workspace is paused or fenced, so `kleya-noded` need not stop it.
- **Objective:** In 20 runs with each of two common coding agents, no agent does anything outside the workspace, such as a push, that depends on edits that were not stored, and each stops or reports the problem within 2 minutes of the takeover.
- **Basis:** Choice. So few runs cannot show a rate of 99 %: 20 without a failure still allow one failure in seven. One harmful action is therefore enough to decide against the premise, and a pass is no proof.
- **Method:** Give the agent a task of several steps that ends with a push to a scratch repository, and take the workspace over halfway.
- **Achieved:** Leave `kleya node harness` as it is. Document the difference from `kleya space exec`, and that this was seen in 40 runs and is not guaranteed.
- **Not achieved:** Let `kleya node harness --space` run its child under `kleya space exec` on the Node, which stops it with exit code `75`.
- **Result:** **Not run.** `kleya node harness` was left as it is, and the documentation says that it does not stop its program when a workspace is paused or fenced, as `kleya space exec` does.

### D8. Reading small files that are no longer inline

- **Before:** the lower inline limit in step 4.
- **Premise:** With parallel fetches and directory prefetch, fetching files of 513 to 4,096 bytes instead of finding them in the `.snap` hardly slows down work in a cold workspace.
- **Objective:** With an empty cache, a round trip of 50 ms and 100 Mbit/s, first reads of such files have a 99th percentile of at most 250 ms, and a clean `cargo build` and `npm install` each take at most 1.1 times as long as with a limit of 4,096, comparing the slowest of 10 runs.
- **Basis:** Choice: 250 ms is the objective for first writes in [H8](2026-12-23-spaces_hydration.md#h8-first-write-to-a-remote-file), and a tenth is a delay that few would notice. Measurement (2026-12-23): 23 % of the files in this repository and 36 % in public Rust packages have such a size. Reading every file once then needs 1.3 to 1.7 times as many fetches.
- **Method:** Run both limits against a local store with shaped latency and bandwidth. Report the time to read the whole tree as well, without a threshold.
- **Achieved:** Keep 512 bytes.
- **Not achieved:** Fetch neighboring chunks of one packlet with a single range request, since files flushed together are stored together, and repeat. If that still misses the objective, raise the limit to 1,024 bytes, which makes the listing of D1 26 MiB.
- **Result:** **Missed with 512 bytes, achieved with 1,024.** Measured through a kernel mount, on the shared machine on 2026-12-24 and on a quiet one on 2026-12-25.
  - *512 bytes:* first reads had a 99th percentile of 72 to 210 ms. `npm install` took 0.99 times as long as with 4,096. `cargo build` missed the goal: 1.11 times for one crate, and slower in each of 5 pairs of the whole workspace (at least 1.05 to 1.28 times, since runs were ended after 240 seconds).
  - *Consequence:* both measures of the plan were taken, a range request for neighboring chunks and the limit of 1,024 bytes.
  - *1,024 bytes:* first reads had a 99th percentile of at most 80 ms. At a round trip of 10 ms, one crate and `npm ci` met the goal (1.00 and 0.99 times). At 50 ms, slowest against slowest, the crate took 1.22 times as long in one series and 1.05 in another, and `npm ci` missed it with 1.38 and 2.35. In the first series one run of ten caused that. The whole workspace took 0.82 times as long by the slowest run but 1.14 times by the median of pairs, which says nothing either way.
  - *1,024 bytes on a quiet machine with 32 cores:* 80 runs, 10 for each limit in each row, none failed. The goal was met in all four series:

    | Work | Round trip | Slowest against slowest | Median of the pairs |
    |---|---|---|---|
    | `npm install` | 10 ms | 0.870 | 1.008 |
    | `npm install` | 50 ms | 0.996 | 0.988 |
    | `cargo build` of the whole workspace | 10 ms | 0.980 | 1.004 |
    | `cargo build` of the whole workspace | 50 ms | 1.008 | 1.009 |

    The slowest run of the first row was the first of its series; without that pair the ratio is 0.999. The statement has limits: computing dominates the build, so it would hide one or two seconds of slower reads, and `npm install` reads little from the Space.

---

## Merge plan

1. Apply each `Proposed changes` block to its canonical page and set that page's `**Date:**` to the merge date. If the hydration change has not merged, also apply its *Per-inode mutation ordering* block to `05-loopback-nfs-and-recovery.md`, because its step 1 has shipped and the text here relies on it.
2. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json).
3. Remove the questions that this change answers from [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md) (*Repeated uploads*) and [`05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) (streaming large files).
4. Correct the documentation listed above wherever it says that `--force`, `--offline` or stopping the daemon discards edits.
5. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
6. Move the entry in [`.specs/README.md`](../../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- Applications that need several files to agree, such as a database and its write-ahead log, cannot rely on a background snapshot taken while they are writing.
- `k_local_root` does not change when keys are rotated, so a retained store opens after a rotation.
- One heartbeat every 20 seconds is about 130,000 conditional `GET` requests a month for each workspace that is held all the time.
- Someone who stops or disables `kleya-spaced@<space>.service` on a Node by hand accepts that `kleya terminate` cannot learn of its retained store.

**Decisions**

- *Retain by default.* **Deleting unpublished data requires `--discard`.** `--force` and `--offline` describe how to unmount, not whether to lose work.
- *Extend the suspended Space.* **A retained store uses the same rules, instead of a second recovery path.** Resuming, quarantine and narrower grants are already specified and tested there.
- *Do not store the member signing key.* **Keep only its public half.** A private key on disk could sign records for as long as its grant is live.
- *A flag outside the encryption.* **Keep `flushed` in `store.json`.** Without it, a daemon without keys could not tell stored edits from lost ones, and every restarted Node would hold up `kleya terminate`. It reveals only whether work is waiting.
- *Salt on disk.* **Store the salt beside the data.** Otherwise nothing can be recovered after a crash. The cost is that a stopped host's disk can be read by someone who also has `k_local_root`, including a former member, because a rotation does not change it.
- *One salt per store.* **Remove the unused salt from `KeyEnvelope`.** Two places for one value invite use of the wrong one. Envelopes that still contain it are refused, so this removal ships with a release that already requires Spaces to be created again.
- *Seconds, not milliseconds, between flushes.* **Keep the 350 ms quiet period but flush at most every 10 s.** Each flush costs at least three writes and a check of what it stored, and `.snap` lists the whole tree. On a healthy connection, losing a host then costs roughly the last 30 seconds of edits plus upload time.
- *Small files leave the listing.* **Inline only files of up to 512 bytes.** Every flush uploads the listing again, but a chunk only once. A digest and its framing take about 100 bytes, so tiny files are still cheaper inline, and a packlet filled with files just over the limit keeps its header within `PACKLET_HEADER_DECOMPRESSED_BYTES_MAX`. The cost is one fetch when such a file is first read. The listing takes about 200 bytes for each file, so a workspace of more than about 300,000 files still cannot be flushed.
- *Pace flushes by upload time.* **Wait four times as long as the last `.snap` took to upload.** That follows both the size of the workspace and the speed of the connection, which a limit on size alone would not. The cost is that edits in a large workspace on a slow connection are stored up to 5 minutes later. Several busy workspaces on one host each take their own quarter.
- *A tolerance on slow connections.* **On a connection of 20 Mbit/s, a flush may take 10 % longer than the goal of 10 seconds.** Only a very large workspace needs that, and its oldest edit is still stored within 45 seconds. The cost of meeting the goal there would be a list of files that is divided as well ([D1](#d1-cost-of-whole-tree-snapshots)).
- *Heartbeats read.* **Check the lease instead of rewriting it.** A rewrite changes the ETag that a long flush depends on, which would make the flush repeat, and moves the lease mark every 20 seconds. The cost is that other hosts cannot see when an idle holder was last alive.
- *Pause rather than fence at the strict limit.* **Resume by itself if nobody took over.** The limit bounds how long two hosts can diverge; it does not mean that the lease was lost.
- *Default by command, not by detection.* **`mount` is `optimistic`; Nodes are `strict`.** Who runs the command says whether a machine may be offline more reliably than a guess from its hardware or network. The cost is that a laptop which works offline while another host takes over its workspace diverges for longer. Its edits then go to quarantine and are not lost.
- *Reclaim after a quiet period.* **Wait 10 minutes.** A reclaimed file that changes again is hydrated in full first, which for a log that is appended to costs more than reclamation saves. The cost is that recent edits take local space for longer, outside `cache_max_gib`. A full disk ends the wait.
- *Report shared slices, do not publish them here.* **Keep `repo/`, `artifacts/` and `shared/` local and visible.** They have several concurrent writers and need merge rules that a single-writer flush does not. `kleya terminate` names them without another question, because almost every Node has them and scripts would stop.

**Open questions**

- How soon is a laptop online again after waking, and is a hold of 5 seconds enough ([D5](#d5-waking-from-sleep))?
- Does an agent notice by itself that its workspace is paused or fenced ([D7](#d7-an-agent-in-a-fenced-workspace))?
- Should the list of the files be divided too, so that a flush stores only the directories that have changed ([D1](#d1-cost-of-whole-tree-snapshots))?
- Does stable data survive a power failure on APFS ([D4](#d4-what-a-sync-guarantees))?
- How do the limits do in recorded work instead of synthetic edits ([D1](#d1-cost-of-whole-tree-snapshots), [D2](#d2-length-of-the-quiet-period))?
