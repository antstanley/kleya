# 06 — Local Spaces IPC, Daemon Lifecycle and CLI Dispatch

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces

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
kleya space daemon status <name>
kleya space daemon stop <name> [--force]
```

`kleya space init` persists `SpaceConfig` atomically at `~/.config/kleya/spaces/<name>.json` (`0600`, overridable via `KLEYA_SPACES_DIR`), stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker` when `kleya-spaced` is installed in `capabilities.bin_dir`. `kleya space mount` defaults `--mountpoint` to `~/space/<name>`.

---

## Daemon lifecycle and unmounted worker mode

- **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (`kleya-spaced serve --space <name>`, or `kleya-spaced@<space>.service` on Linux Nodes) acquiring a non-blocking exclusive `0600` flock on `<state_dir>/<space>/lock` (`~/.local/share/kleya-space/<space>/lock`, overridable via `KLEYA_SPACE_STATE_DIR`) before cleaning stale `run-*` directories, opening the encrypted `redb` database, encrypted NVMe cache and upper store, `127.0.0.1` loopback NFSv3 listener, and `<run>/caps/spaces/<space>.sock` (`0600`, bounded to 64 concurrent IPC connections), and registering `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`), while a background expiry watcher immediately zeroizes `AttachSubkeys`, active credentials, and commit-signing keys when `SpaceGrant.expires_at` passes.
- **Short-lived unmounted S3 worker mode (`kleya-spaced worker`):** `kleya space init`, `kleya space gc`, and unmounted `kleya space verify-commit` spawn `kleya-spaced worker` (closing inherited descriptors above stderr), write one `WorkerRequest` JSON document (`<= 1 MiB`, read into `Zeroizing` memory; non-dry-run `gc` carries a root-signed `WorkerLockAuthority` so `refs/git_lock.sealed` is acquired before scanning live roots and candidates) to stdin, and read one `WorkerResponse` JSON document from stdout so `kleya` CLI never links `aws-sdk-s3` or `redb`.
- **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` (and `kleya space daemon stop`) flushes dirty snapshots and packlets to S3 in causal `.spack` -> `.snap` -> `WorkspaceLease` order, releases active workspace leases (unless `--offline`), unmounts the OS mountpoint, deletes `peers/<endpoint_mac>.sealed`, sends `BusRequest::UnregisterCapability` to `kleyad`, zeroizes in-memory keys, and stops `kleya-spaced`. Upgrading `kleya-spaced` on disk never kills active mounts (`stage-only`); operators adopt a newly staged binary by running `kleya space unmount` (or `kleya space daemon stop`) followed by `kleya space mount`.

---

## Assumptions and open questions

**Assumptions**

- `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.

**Decisions**

- *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
- *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.

**Open questions**

- (None at this stage.)
