# 06 — Local Spaces IPC, Daemon Lifecycle and CLI Dispatch

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../07-error-model.md`](../../07-error-model.md).

`kleya-spaced` exposes no human CLI; every operator and agent action runs through `kleya space ...` and communicates with `kleya-spaced` over owner-only `0600` Unix sockets using versioned `SpaceIpcRequest` / `SpaceIpcResponse` frames (`ipc_version = 1`).

---

## `kleya space` command mapping

```text
kleya space init <space> --bucket <s3-uri> [--endpoint-url <url>] [--region <r>] [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>] [--repo <path>] [--vcs jj|git|both]
kleya space mount <space> <mountpoint> [--ws <ws>] [--lease-mode optimistic|strict] [--cache-max-gib <n>]
kleya space unmount <space-or-mountpoint> [--force] [--offline]
kleya space status [<space>] [--json]
kleya space ws create <space> <ws> [--vcs jj|git|both] [--from <rev>]
kleya space ws list <space> [--json]
kleya space ws attach <space> <ws> [--takeover] [--lease-mode optimistic|strict]
kleya space ws release <space> <ws>
kleya space attach <space> --node <handle> --ws <ws> [--vcs jj|git|both] [--ttl <seconds>] [--takeover]
kleya space scratch link <space> <ws> <relpath> [--unencrypted-host-scratch]
kleya space artifact publish <space> <source-file> <artifact-relpath>
kleya space creds grant <space> --creds <presets> [--persist-s3]
kleya space creds revoke <space>
kleya space verify-commit <space> <rev> [--json]
kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
kleya space exec --space <space> --ws <ws> -- <program> [arg...]
kleya space gc <space> [--dry-run] [--yes]
kleya space daemon [status | stop | restart] [<space>]
```

`--bucket s3://<bucket>[/<prefix>]` populates `SpaceConfig.bucket` and `SpaceConfig.prefix`. `--key-store` also accepts shorthands `keychain` and `wincred`, normalizing them to `macos-keychain` and `windows-credential-manager`.

---

## Daemon lifecycle and unmounted worker mode

- **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (or `kleya-spaced@<space>.service` on Linux Nodes) owning `~/.config/kleya/spaces/<space>/lock`, the encrypted `redb` database, encrypted NVMe cache and upper store, `127.0.0.1` loopback NFSv3 listener, and `<run>/caps/spaces/<space>.sock` (`0600`), then registers `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`).
- **Short-lived unmounted S3 worker mode:** When a Space is not currently mounted locally, `kleya space init`, `kleya space gc`, and `kleya space verify-commit` spawn `kleya-spaced` in one-shot stdio worker mode (closing inherited descriptors above stderr) so `kleya` CLI never links `aws-sdk-s3` or `redb`.
- **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` flushes dirty snapshots and packlets to S3, releases active workspace leases (unless `--offline`), unmounts the OS mountpoint, removes `/var/tmp/kleya-space/<space>/`, deletes `peers/<endpoint_mac>.sealed`, unregisters from `kleyad`, zeroizes in-memory keys, and stops `kleya-spaced`. Upgrading `kleya-spaced` on disk never kills active mounts; `kleya space daemon restart <space>` performs an explicit flush-unmount-remount cycle when the operator chooses to adopt a newly staged binary.

---

## Assumptions and open questions

**Assumptions**

- `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.

**Decisions**

- *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
- *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.

**Open questions**

- (None at this stage.)
