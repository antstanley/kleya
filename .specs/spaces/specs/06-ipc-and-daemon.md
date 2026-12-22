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
kleya space recover <name> [--copied | --ws <ws> [--mark <epoch>:<updated_at>:<root_snapshot>]]
kleya space daemon status <name>
kleya space daemon stop <name> [--force]
```

`kleya space init` persists `SpaceConfig` atomically at `~/.config/kleya/spaces/<name>.json` (`0600`, overridable via `KLEYA_SPACES_DIR`), stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker` when `kleya-spaced` is installed in `capabilities.bin_dir`. `kleya space mount` defaults `--mountpoint` to `~/space/<name>`.

---

## Daemon lifecycle and unmounted worker mode

- **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (`kleya-spaced serve --space <name>`, or `kleya-spaced@<space>.service` on Linux Nodes) acquiring a non-blocking exclusive `0600` flock on `<state_dir>/<space>/lock` (`<state_dir>` is `$XDG_STATE_HOME/kleya/spaces` or `~/.config/kleya/spaces`, `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`) before cleaning stale `run-*` directories, opening the encrypted `redb` database, encrypted NVMe cache and upper store, `127.0.0.1` loopback NFSv3 listener, and `<run>/caps/spaces/<space>.sock` (`0600`, bounded to 64 concurrent IPC connections), and registering `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`), while a background expiry watcher immediately zeroizes `AttachSubkeys`, active credentials, and commit-signing keys when `SpaceGrant.expires_at` passes.
- **Short-lived unmounted S3 worker mode (`kleya-spaced worker`):** `kleya space init`, `kleya space gc`, unmounted `kleya space verify-commit`, and `kleya space recover` spawn `kleya-spaced worker` (closing inherited descriptors above stderr), write one `WorkerRequest` JSON document (`<= 1 MiB`, read into `Zeroizing` memory; non-dry-run `gc` carries a root-signed `WorkerLockAuthority` so `refs/git_lock.sealed` is acquired before scanning live roots and candidates) to stdin, and read one `WorkerResponse` JSON document from stdout so `kleya` CLI never links `aws-sdk-s3` or `redb`. `gc`, `verify-commit` and `recover` first read and verify `manifest.sealed`, because its `store_copies` decide how storage times are judged. Without a manifest there are no copy windows, and `recover` without `--ws` exits `2`. `recover` passes a manifest already signed by the root key, or a `WorkerLockAuthority` whose grant is limited to the one workspace. The root key never reaches the worker. The worker finds `lease-marks.json` in the default state directory for the current user, so it does not see the marks of a daemon started with `--state-dir` or `--system-node`.
- **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` (and `kleya space daemon stop`) flushes dirty snapshots and packlets to S3 in causal `.spack` -> `.snap` -> `WorkspaceLease` order, releases active workspace leases (unless `--offline`), unmounts the OS mountpoint, deletes `peers/<endpoint_mac>.sealed`, sends `BusRequest::UnregisterCapability` to `kleyad`, zeroizes in-memory keys, and stops `kleya-spaced`. Upgrading `kleya-spaced` on disk never kills active mounts (`stage-only`); operators adopt a newly staged binary by running `kleya space unmount` (or `kleya space daemon stop`) followed by `kleya space mount`.

---

## Recovery

`kleya space recover` repairs what the rules in ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) refuse. It uses the root key and `kleya-spaced worker`, so the Space need not be mounted. A repair asks for confirmation, which defaults to no; declining, or having no terminal, exits `10`.

**`kleya space recover <name>`** checks every record in the table of ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) against rules 1 to 4, and compares leases with this host's marks; a marked workspace without a lease fails. It prints the object key and reason for each failure, up to `RECOVER_FAILURES_MAX` of them and `RECOVER_FAILURE_KEYS_BYTES_MAX` bytes of keys, and the total. The key of a lease holds only a keyed hash, so the worker names its workspace on stderr if the lease can still be opened. Whether a grant is still live does not matter here: the `PeerPresence` that a terminated Node left behind passes if it was written while its grant was live. It does not check `refs/git_lock.sealed`, `grants/current.sealed` or the snapshots that records name. It changes nothing. It exits `0` if every record passes and `1` if any fails.

**`kleya space recover <name> --copied`** accepts a bucket whose objects were copied from another. The worker proposes one `StoreCopyWindow` that covers the storage times of all records failing only because of time. A record dated more than `RECORD_TIME_SKEW_SECONDS` after its storage time also fails because of time, but no window can cover it. `kleya` shows the window and the number of records, signs a manifest with the window added, and the worker checks every record again under it. If all pass, the worker replaces `manifest.sealed` with `If-Match` and the command exits `0`; otherwise it changes nothing, lists the failures and exits `1`. A window longer than `STORE_COPY_WINDOW_SECONDS_MAX`, or a seventeenth window, is refused. If no record fails because of time, there is no window to add: `kleya` asks nothing, changes nothing, and exits as the plain check does.

A window makes the records inside it depend on their own timestamps again, so what goes into the new bucket matters:

1. Stop all writers. Run `kleya space recover <name>` on the old bucket. Repair each lease that it reports with `--ws`, and delete every other object that it reports.
2. Create the new bucket with no access for former members, copy the objects, and point `SpaceConfig` at it. Copy everything outside `snapshots/` and `packlets/` with single-request copies, not multipart ones.
3. Run `kleya space recover <name> --copied`, then attach the Space again on each host. A daemon reads the manifest when it receives a grant.

S3 replication keeps the original times and needs no recovery. Restoring an earlier object version by copying it is a copy.

**`kleya space recover <name> --ws <ws>`** asks for confirmation and publishes a new lease when the stored one is missing or unverifiable, or does not pass a mark. The marks are this host's and the one given with `--mark`. Below, the mark is the newer of the two, or the one given if neither is newer. If another host refused the lease, such as a Node without the root key, pass the mark from its error message. Run it before the next `kleya space gc`, which may delete the snapshot that only the mark names. Under `refs/git_lock.sealed`, the worker writes a lease with no holder and `epoch` one above the mark, conditional on the object it found. `root_snapshot` is the mark's snapshot if that object exists and verifies, or if it is the empty workspace, which has no object; otherwise it is the snapshot of the stored lease, if that lease passes every rule except the marks. If neither is available, or there is no mark for the workspace, the command exits `2`. If the stored lease already passes, nothing is changed and the command exits `0`. The result states the epoch and which snapshot was used. If the workspace moved on without this host or the given mark knowing, the epoch can still be too low; the host that knows better refuses it, and the command is repeated with that host's mark. A daemon that still holds the workspace is then fenced in the usual way and keeps its edits in quarantine.

The worker answers each request as follows. A request that cannot be carried out returns `error`, as for every worker command.

| `WorkerRequest` | `WorkerResponse` |
|---|---|
| `recover-check` | `recover-report` |
| `recover-copied` | `ok` once the manifest is replaced; `recover-report` if any record still fails |
| `recover-lease` | `lease-recovered` once a lease is written; `ok` if the stored lease already passes |

---

## Assumptions and open questions

**Assumptions**

- `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.

**Decisions**

- *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
- *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, `recover`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.

**Open questions**

- (None at this stage.)
