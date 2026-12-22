# 06 — Local Spaces IPC, Daemon Lifecycle and CLI Dispatch

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../07-error-model.md`](../../07-error-model.md).

`kleya-spaced` exposes no human CLI; every operator and agent action runs through `kleya space ...` and communicates with `kleya-spaced` over owner-only `0600` Unix sockets using versioned `SpaceIpcRequest` / `SpaceIpcResponse` frames (`ipc_version = 1`).

---

## `kleya space` command mapping

```text
kleya space init <name> --bucket <bucket> [--prefix <prefix>] [--endpoint-url <url>] [--region <r>]
                 [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>]
                 [--vcs git|jj|both] [--cache-max-gib <n>] [--no-commit-signing]
                 [--author-name <name> --author-email <email>]
kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--lease-mode strict|optimistic]
kleya space unmount <name> [--force] [--offline]
kleya space status <name> [--json]
kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
kleya space ws release <name> <ws>
kleya space ws list <name> [--json]
kleya space attach <name> --node <handle> [--ws <ws>] [--mountpoint <path>]
                   [--lease-mode strict|optimistic] [--grant-ttl-hours <hours>]
kleya space scratch <path|clean> <name>
kleya space artifact publish <name> <file> [--key <relpath>]
kleya space artifact list <name> [--json]
kleya space artifact get <name> <key> <dest>
kleya space creds sync <name> --preset <preset>... [--persist-s3] [--node <handle>]
kleya space creds revoke <name> [--node <handle>]
kleya space verify-commit <name> <rev> [--json]
kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
kleya space exec --ws <ws> <name> -- <program> [arg...]
kleya space gc <name> [--dry-run]
kleya space recover <name> [--copied | --ws <ws> [--mark <epoch>:<updated_at>:<root_snapshot>] [--accept-loss]]
kleya space daemon status <name>
kleya space daemon stop <name> [--force]
```

`kleya space init` persists `SpaceConfig` atomically at `~/.config/kleya/spaces/<name>.json` (`0600`, overridable via `KLEYA_SPACES_DIR`), stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker` when `kleya-spaced` is installed in `capabilities.bin_dir`. `kleya space mount` defaults `--mountpoint` to `~/space/<name>`.

---

## Daemon lifecycle and unmounted worker mode

- **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (`kleya-spaced serve --space <name>`, or `kleya-spaced@<space>.service` on Linux Nodes) acquiring a non-blocking exclusive `0600` flock on `<state_dir>/<space>/lock` (`<state_dir>` is `$XDG_STATE_HOME/kleya/spaces` or `~/.config/kleya/spaces`, `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`) before cleaning stale `run-*` directories, opening the encrypted `redb` database, encrypted NVMe cache and upper store, the owner-only NFSv3 endpoint described in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#mount-access-control) when a mountpoint is requested, and `<run>/caps/spaces/<space>.sock` (`0600`, bounded to 64 concurrent IPC connections), and registering `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`), while a background expiry watcher immediately zeroizes `AttachSubkeys`, active credentials, commit-signing keys, and the ML-KEM-768 key pair (which it replaces) when `SpaceGrant.expires_at` passes, then unmounts and suspends the Space as described in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry). Running `kleya space mount` (or `kleya space attach --node`) again resumes a suspended Space with its unflushed edits. `Status` reports `mounted = false` while a Space that has a mountpoint is not mounted.
- **Short-lived unmounted S3 worker mode (`kleya-spaced worker`):** `kleya space init`, `kleya space gc`, unmounted `kleya space verify-commit`, and `kleya space recover` spawn `kleya-spaced worker` (closing inherited descriptors above stderr), write one `WorkerRequest` JSON document (`<= 1 MiB`, read into `Zeroizing` memory; non-dry-run `gc` carries a root-signed `WorkerLockAuthority`, valid for `GC_GRANT_TTL_SECONDS`, with which the worker holds and renews `refs/git_lock.sealed` from before the scan until after the last deletion) to stdin, and read one `WorkerResponse` JSON document from stdout so `kleya` CLI never links `aws-sdk-s3` or `redb`. `gc`, `verify-commit` and `recover` first read and verify `manifest.sealed`, because its `store_copies` decide how storage times are judged. Without a manifest there are no copy windows, and `recover` without `--ws` exits `2`. `recover` passes a manifest already signed by the root key, or a `WorkerLockAuthority` whose grant is limited to the one workspace. The root key never reaches the worker. The worker finds `lease-marks.json` in the default state directory for the current user, so it does not see the marks of a daemon started with `--state-dir` or `--system-node`. The `gc-report` response lists the unreferenced objects older than `GC_RETENTION_SECONDS`, the number deleted, and in `retained_recent` the number of newer snapshots and packlets, which this run did not consider. A `gc` that stops early returns an error that states how many objects it had deleted.
- **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` (and `kleya space daemon stop`) runs the steps of [Teardown and grant expiry](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) in order: write back and unmount the OS mountpoint, close the NFSv3 endpoint, flush dirty snapshots and packlets to S3 in causal `.spack` -> `.snap` -> `WorkspaceLease` order, release active workspace leases and delete `peers/<endpoint_mac>.sealed`, and zeroize in-memory keys. It then sends `BusRequest::UnregisterCapability` to `kleyad` and stops `kleya-spaced`. `--offline` skips the flush and the release. `kleya terminate` sends the same request, without `--force`, to each Space on the Node, and asks before it goes on if one does not confirm it (see [Terminate](../../06-launch-and-connect.md#terminate)). `kleya cap disable spaces` sends it to each local Space and stops with the error of the first one that fails, which stays registered. If a flush cannot be confirmed, unmount fails with `FlushIncomplete` and the Space stays attached with its leases and local data, unless `--force` is given. Upgrading `kleya-spaced` on disk never kills active mounts (`stage-only`); operators adopt a newly staged binary by running `kleya space unmount` (or `kleya space daemon stop`) followed by `kleya space mount`.

---

## Recovery

`kleya space recover` repairs what the rules in ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) refuse. It uses the root key and `kleya-spaced worker`, so the Space need not be mounted. A repair asks for confirmation, which defaults to no; declining, or having no terminal, exits `10`.

**`kleya space recover <name>`** checks every record in the table of ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) against rules 1 to 4, and compares leases with this host's marks; a marked workspace without a lease fails. It prints the object key and reason for each failure, up to `RECOVER_FAILURES_MAX` of them and `RECOVER_FAILURE_KEYS_BYTES_MAX` bytes of keys, and the total. The key of a lease holds only a keyed hash, so the worker names its workspace on stderr if the lease can still be opened. Whether a grant is still live does not matter here: the `PeerPresence` that a terminated Node left behind passes if it was written while its grant was live. For a record that passes, it also checks the snapshot that the record names. A `WorkspaceLease` or `SliceRoot` fails as `incomplete` unless that snapshot is [complete](03-sparse-storage-and-s3.md#snapshot-commit-and-garbage-collection), and a `QuarantineRecord` fails if the `.snap` object is missing. It does not check `refs/git_lock.sealed` or `grants/current.sealed`. It changes nothing. It exits `0` if every record passes and `1` if any fails.

**`kleya space recover <name> --copied`** accepts a bucket whose objects were copied from another. The worker proposes one `StoreCopyWindow` that covers the storage times of all records failing only because of time. Completeness is not checked here, so a damaged snapshot does not hold up the rest of the bucket. A record dated more than `RECORD_TIME_SKEW_SECONDS` after its storage time also fails because of time, but no window can cover it. `kleya` shows the window and the number of records, signs a manifest with the window added, and the worker checks every record again under it. If all pass, the worker replaces `manifest.sealed` with `If-Match` and the command exits `0`; otherwise it changes nothing, lists the failures and exits `1`. A window longer than `STORE_COPY_WINDOW_SECONDS_MAX`, or a seventeenth window, is refused. If no record fails because of time, there is no window to add: `kleya` asks nothing, changes nothing, and exits as the plain check does.

A window makes the records inside it depend on their own timestamps again, so what goes into the new bucket matters:

1. Stop all writers. Run `kleya space recover <name>` on the old bucket. Repair each lease that it reports with `--ws`, and delete every other object that it reports.
2. Create the new bucket with no access for former members, copy the objects, and point `SpaceConfig` at it. Copy everything outside `snapshots/` and `packlets/` with single-request copies, not multipart ones.
3. Run `kleya space recover <name> --copied`, then attach the Space again on each host. A daemon reads the manifest when it receives a grant.

S3 replication keeps the original times and needs no recovery. Restoring an earlier object version by copying it is a copy.

**`kleya space recover <name> --ws <ws>`** repairs one workspace whose stored lease fails. A lease fails when it is missing or unverifiable, does not pass a mark, or names a snapshot that is not complete. If the lease passes, nothing is changed and the command exits `0`, so running it twice is safe.

The marks are this host's and the one given with `--mark`. Below, the mark is the newer of the two, or the one given if neither is newer. If another host refused the lease, such as a Node without the root key, pass the mark from its error message.

The worker first makes a plan and changes nothing. It takes the first complete snapshot in this order:

1. The snapshot given with `--mark`, or without that option the marked one. This candidate is left out if the lease passes every rule except completeness, because the lease then passes every mark, and an old mark must not lead back past newer work. A mark given with `--mark` is used here even if this host has a newer one, because the operator chose it.
2. The snapshot of the stored lease, if the lease passes every rule except the marks.
3. Another stored snapshot of the workspace, highest `epoch` first, then latest `created_at`, then highest digest. Its header must verify with a writer grant for the workspace that was live at `created_at`, and the store must have received it no earlier than `RECORD_TIME_SKEW_SECONDS` before `created_at` and no later than `FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS` after it. The later limit does not apply to an object stored within a `StoreCopyWindow` of the manifest. No accepted lease vouches for such a snapshot, so the question names its writer. The empty workspace is chosen only under items 1 and 2, or with `--accept-loss` if nothing can be read. In the order of this item it comes after every stored snapshot.

If a complete snapshot comes before the chosen one in the order of item 3, the plan also names the first of them, and the question says that a newer complete snapshot exists, with its epoch, time and writer and the `--mark` value that selects it. That mark names the snapshot and is made newer than all others: its `epoch` is one below that of the new lease described below, and its `updated_at` is the later of the snapshot's `created_at` and one second after the latest `updated_at` of the marks and of the stored lease, if that lease passes every rule except the marks and completeness. A flush that stopped before its lease update leaves such a snapshot, and so does a mark that is out of date. The command therefore never goes back past a newer complete snapshot without saying so.

`kleya` prints the reason the lease fails and the plan, then asks. The question defaults to no; declining, or having no terminal, exits `10`:

```text
lease of workspace 'agent-1' fails: incomplete
2 files are lost from its snapshot of 2026-12-20 14:02 UTC (epoch 7):
  repo/src/main.rs
  repo/data/input.bin
recover workspace 'agent-1' in Space 'work' from the snapshot of 2026-12-20 09:15 UTC (epoch 6, written by 3f9c…e1)? Later changes are not kept. [y/N]
```

With a newer complete snapshot, these lines come before the question:

```text
a newer complete snapshot exists: 2026-12-20 11:40 UTC (epoch 7, written by 3f9c…e1)
  to use it, answer no and add --mark 7:1797775325:<root_snapshot>
```

If the chosen snapshot is the empty workspace, the question says that the workspace will be empty, in place of a time, epoch and writer.

The question has no time limit; Ctrl-C ends it like a no. Until the repair is written nothing may name the chosen snapshot, so a `gc` can delete it while the operator decides. After a yes, the worker therefore takes `refs/git_lock.sealed`, renews it as `gc` does, and makes the plan again:

| Result under the lock | What the worker does |
|---|---|
| The stored lease passes now | Leaves it alone; the command exits `0` |
| The same stored lease, chosen snapshot, newer complete snapshot (or none) and lost files as in the plan that was confirmed | Writes the new lease |
| Anything else | Changes nothing; the command fails with `Io` (74), says what changed, and can be repeated |

The new lease has no holder, names the chosen snapshot and is written with a condition on the object that the plan found. Its `epoch` is one above the highest of the mark, the stored lease if it passes every rule except the marks and completeness, the header of the chosen snapshot, if it has one, and the header of the newer complete snapshot that the plan names. After the write, the worker reads the lease back and checks once more that its snapshot is complete, because a collection that was paused past the end of its lock may still have had a delete request under way. Only then does the command report success. If this last check fails or cannot be made, the command fails with `Io` (74) and says that the lease was replaced and that the repair must be repeated. The result states the epoch, which snapshot was used and how many files were left out.

The next `kleya space gc` deletes the replaced snapshot if it was uploaded more than `GC_RETENTION_SECONDS` ago, so copy out what is still wanted before running it.

**When files are lost.** Whenever a newer snapshot than the chosen one can be read but is not complete, the plan lists every file in it that has a chunk in no stored packlet. The same list is given when no snapshot is complete; the command then changes nothing and exits `1`. The list stops at `RECOVER_LOST_FILES_MAX` files or `RECOVER_LOST_BYTES_MAX` and always gives the total. A host that still has the workspace may hold the missing files in its local store, so copy them out there first. With `--accept-loss`, the plan takes the first candidate whose `.snap` object can be read, complete or not, and leaves out its lost files. After the plan has been confirmed and made again under the lock, the worker uploads the remaining tree as a new `.snap`, which refers to the packlets that already hold its chunks, and the new lease names it. If no candidate can be read, the plan is an empty workspace. In both cases the question gives the number of files, or says that the workspace will be empty. `--accept-loss` never skips the question.

**What counts as missing.** An object is missing only if a listing omits it and a request for its key returns "not found". A packlet does not hold its chunks if its header fails to decrypt or verify on two reads, or if its size is not the one its header implies. Any other failure, such as a timeout, a refusal or a partial listing, stops the command with `Io` (74) and changes nothing. The plan made under the lock looks for every missing object again, so a lease whose objects have reappeared stays.

**What the check costs.** The worker reads the `.snap` of each candidate, lists `packlets/` once, and reads the header of each packlet with two range requests, `RECOVER_READS_MAX` at a time. For 1 TiB in packlets of 8 MiB that is about 131,000 packlets and 262,000 requests. A repair does this three times: for the plan, under the lock, and after the write. It holds the chunk digests of the candidates in memory, not those of the whole store, and downloads no file content. The check therefore proves that a packlet of the right size holds each chunk, not that every stored byte is intact; content is verified when it is read.

If there is neither a mark nor a stored lease that passes the other rules, nothing shows which epoch the workspace had reached, and the command exits `2`. Run it before the next `kleya space gc`, which may delete a snapshot that only the mark names. If the workspace moved on without this host or the given mark knowing, the epoch can still be too low. The host that knows better refuses it, and the command is repeated with that host's mark. A daemon that still holds the workspace is then fenced in the usual way and keeps its edits in quarantine. If the command is interrupted before the lease is written, the stored lease is unchanged, and a later `gc` removes any object already uploaded.

The worker answers each request as follows. A request that cannot be carried out returns `error`, as for every worker command.

| `WorkerRequest` | `WorkerResponse` |
|---|---|
| `recover-check` | `recover-report` |
| `recover-copied` | `ok` once the manifest is replaced; `recover-report` if any record still fails |
| `recover-lease` with `apply` null | `recover-plan`; `ok` if the stored lease already passes |
| `recover-lease` with the confirmed plan in `apply` | `lease-recovered` once a lease is written and checked; `ok` if the stored lease passes after all; `error` with code `io` if the plan no longer holds or the check after the write fails |

---

## Assumptions and open questions

**Assumptions**

- `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.

**Decisions**

- *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
- *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, `recover`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.
- *Complete snapshots first.* **`recover --ws` restores an older complete snapshot by default and offers the newer one without its lost files only with `--accept-loss`.** The first loses recent changes and the second loses named files. Both losses are printed before the question, and the operator chooses.
- *The mark in the question.* **It is newer than every known mark and lease, instead of carrying the epoch and time of the snapshot's header.** A lease or another mark can be newer than that header, and the option would then be ignored without a word.
- *A mark protects against an older lease and nothing else.* **It is not used when the lease passes it.** A mark can be many flushes old. If only the content is damaged, the newest complete snapshot is the best repair. If the mark is needed, because the lease is gone or replaced, it is still the only choice that a verified lease vouches for, so it stays first and the question names anything newer.
- *Make the plan again after the question.* **Compare the whole plan under the lock, not only the lease.** The operator agreed to one snapshot and one list of lost files. A lock held during the question would block Git ref updates for as long as nobody answers.
- *Repair one workspace at a time.* **The plain check finds damage in the whole Space, and `--ws` repairs one lease.** Each repair fences the host that holds the workspace, so it should be a decision for each.

**Open questions**

- (None at this stage.)
