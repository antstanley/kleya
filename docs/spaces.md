# Spaces Guide

A **Space** is a client-side-encrypted, sparse S3-backed distributed workspace mounted locally via loopback **NFSv3** (zero FUSE, zero kernel extensions). Multiple hosts — your laptop and any number of remote Nodes — share one Git/Jujutsu repository, publish content-addressed artifacts, and work concurrently in isolated, exclusively leased workspaces while keeping heavy build outputs (`target/`, `node_modules/`) strictly local.

## Prerequisites & S3-compatible storage setup

Spaces work with any S3-compatible object store supporting conditional writes (`If-Match`, `If-None-Match: "*"`) and HTTP byte-`Range` reads:
- **AWS S3** (standard `AWS_*` credentials or profile)
- **Cloudflare R2** (`--endpoint-url https://<account-id>.r2.cloudflarestorage.com --region auto`)
- **Tigris** (`--endpoint-url https://fly.storage.tigris.dev --region auto`)
- **MinIO** (`--endpoint-url http://127.0.0.1:9000 --region us-east-1`)

Enable the `spaces` capability on each host that will mount the Space:

```bash
kleya cap enable spaces          # local workstation
kleya cap enable spaces --node dev  # paired remote Node
```

On Linux hosts, ensure `nfs-utils` (providing `mount.nfs`) is installed. When `"spaces"` is enabled at AWS Node launch, `kleya-node-aws` installs `nfs-utils` automatically. On macOS, `/sbin/mount_nfs` is built in.

## Initialize and mount a Space

### Initialize (`kleya space init`)

```bash
kleya space init work \
  --bucket my-kleya-spaces \
  --prefix team/work \
  --region eu-west-1 \
  --vcs both \
  --cache-max-gib 20 \
  --author-name "Alice Example" \
  --author-email "alice@example.com"
```

What `init` does:
1. Generates a hybrid `ML-DSA-65 + Ed25519` root signing keypair (`space_id = BLAKE3(root_public_key)`), a 32-byte Space Master AEAD key, and a local cache salt.
2. Saves `~/.config/kleya/spaces/work.json` (`0600`) and stores the root `KeyEnvelope` (`< 400` bytes JSON) in the selected `--key-store`:
   - `file` *(default)*: written directly by `space init` to `~/.config/kleya/spaces/<name>.key` (`0600` in a `0700` directory)
   - `macos-keychain` *(macOS only)*: written directly by `space init` as a generic password under service `dev.kleya.space.<name>`, account `<space_id>`
   - `op`: initialize with `--key-store file`, import the `KeyEnvelope` JSON into 1Password, then set `"key_store": "op"` and `"key_selector": "op://..."` in `<name>.json` (subsequent unlocks run `op read <key_selector>`; passing `--key-store op` directly to `space init` exits `2`)
   - `windows-credential-manager`: reserved in schema (`space init` and unlock currently reject it with exit `2`)
3. Invokes `kleya-spaced worker` (if installed) to sign and upload the encrypted `manifest.sealed` to S3.

### Mount (`kleya space mount`)

```bash
# Mount at ~/space/work and immediately lease workspace "main"
kleya space mount work --ws main

# Custom mountpoint and optimistic offline lease mode
kleya space mount work --mountpoint /tmp/work --ws main --lease-mode optimistic
```

`kleya space mount` auto-starts `kleya-spaced serve --space work` if not already running, mints a 24-hour signed `SpaceGrant`, wraps the derived domain subkeys to the daemon's ephemeral `ML-KEM-768` encapsulation key, zeroizes the root key, and mounts the loopback NFSv3 export:
- **macOS:** `/sbin/mount_nfs -o vers=3,tcp,port=<P>,mountport=<P>,locallocks,nobrowse,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
- **Linux:** `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>` (uses `sudo -n` when non-root)

Check mount, peer, and lease state:

```bash
kleya space status work
kleya space status work --json
```

## Namespace layout & four consistency slices

Inside a mounted Space (for example `~/space/work/`), every path routes deterministically to one of four consistency slices:

| Path | Consistency slice | Behavior |
|---|---|---|
| `repo/.git/objects/`, `repo/.jj/repo/{store,op_store,index}/`, `artifacts/` | **Slice 1 — Union-CAS** | Append-only content-addressed objects (FastCDC 16–256 KiB chunks, 64 KiB average, bundled into 8–16 MiB `.spack` packlets, files <= 4 KiB inline). `artifacts/` is publish-once and read-only once committed. |
| `repo/.git/refs/`, `repo/.git/packed-refs`, `repo/.jj/repo/op_heads/`, `shared/`, `repo/.git/kleya-space/allowed_signers` | **Slice 2 — Coordinated** | Strongly coordinated metadata. Git `.lock` creation under `repo/.git/refs/` or `packed-refs.lock` acquires `refs/git_lock.sealed` (15s TTL). `shared/` fails closed on offline exclusive claims. `allowed_signers` is a virtual read-only OpenSSH signers file. |
| `ws/<ws>/...`, `repo/.git/worktrees/<ws>/...` | **Slice 3 — Leased workspace** | Single-writer checkout governed by an exclusive `WorkspaceLease` with monotonically increasing `epoch`. Dirty writes coalesce over a 350 ms window into encrypted snapshots and `.spack` uploads. |
| `.spaceignore` matches inside `ws/<ws>/` | **Slice 4 — Local scratch** | Strictly host-local NVMe storage; never uploaded to S3 or replicated to peers. (Top-level paths outside `repo/`, `ws/`, `artifacts/`, and `shared/` are read-only.) |

Direct file creation in `repo/` outside `.git/` and `.jj/` is forbidden (`NFS3ERR_ACCES`) — always edit inside a leased workspace under `ws/<ws>/`.

### `.spaceignore` and local scratch

Built-in default `.spaceignore` patterns automatically route heavy build caches and local secrets to Slice 4 (never uploaded):

```gitignore
**/target/
**/node_modules/
**/.venv/
**/__pycache__/
**/.pytest_cache/
**/*.local
**/.env.local
```

Inspect or clean the `<mountpoint>/scratch` helper path if present on disk:

```bash
kleya space scratch path work
kleya space scratch clean work
```

## Workspaces (`jj` workspaces & `git` worktrees)

Spaces support `git`, `jj`, or `both` (the default). Each concurrent human or agent gets its own leased workspace under `ws/<ws>/`:

```bash
# Attach a workspace locally
kleya space ws attach work agent-1
kleya space ws attach work agent-1 --lease-mode optimistic

# List workspaces leased on this host
kleya space ws list work
kleya space ws list work --json

# Flush dirty snapshots and release a workspace lease
kleya space ws release work agent-1

# Explicitly take over a lease held by a dead or disconnected host (bumps epoch)
kleya space ws attach work agent-1 --takeover
```

## Artifacts and `/shared`

Publish immutable build outputs, logs, or test bundles into `artifacts/` (Slice 1) and fetch them from any other host in the Space:

```bash
# Publish a local file (defaults to the file's basename if --key is omitted)
kleya space artifact publish work ./target/coverage.tar.zst --key ci/pr-42/coverage.tar.zst

# List published artifacts
kleya space artifact list work
kleya space artifact list work --json

# Fetch an artifact to local disk
kleya space artifact get work ci/pr-42/coverage.tar.zst ./coverage.tar.zst
```

Files under `<mountpoint>/shared/` use Slice 2 coordinated semantics for small cross-host coordination artifacts (fail-closed when offline).

## Attaching Spaces to remote Nodes

### Option 1: Attach to an already-paired Node

```bash
# Attach and mount the Space at /home/ec2-user/space/work on the remote Node
kleya space attach work --node dev --mountpoint /home/ec2-user/space/work --ws agent-1 --grant-ttl-hours 24
```

`kleya` fetches the remote `kleya-spaced`'s `EnrollInfo` over `kleyad` (`CoreFrame::CapabilityControl`), unlocks your local root `KeyEnvelope`, mints a bounded `SpaceGrant` (clamped to `1..=720` hours, default `24`), wraps `AttachSubkeys` under the daemon's `ML-KEM-768` encapsulation key, sends `AttachGrant`, and zeroizes the root key immediately. The remote Node never receives your root key.

Optional overrides:
- `--mountpoint <PATH>`: target directory on the remote Node where `kleya-spaced` performs the OS loopback NFSv3 mount (if omitted, `kleya-spaced` attaches the Space VFS, `kleya/space/1` mesh, and workspace lease without mounting into the remote OS directory tree)
- `--lease-mode strict|optimistic`: offline lease policy (default `strict`)
- `--grant-ttl-hours <HOURS>`: grant validity window (default `24`)

### Option 2: Single-pass launch + attach

```bash
kleya launch --name worker --space work --ws agent-1 --lease-mode strict --connect
```

You can also attach on demand right before starting a coding harness:

```bash
kleya node harness dev --pty --space work --ws agent-1 -- claude
```

## Unattended hybrid commit signing & `verify-commit`

When `commit_signing` is enabled (the default; pass `--no-commit-signing` to `space init` to disable), `kleya-spaced` automatically derives scoped per-`(workspace, epoch)` signing keys and exposes an OpenSSH `ssh-keygen -Y` compatible shim:

- **`kleya space exec work --ws agent-1 -- <cmd>`** runs `<cmd>` with the workspace's active session credentials, author identity (`GIT_AUTHOR_*`, `GIT_COMMITTER_*`, `JJ_USER`, `JJ_EMAIL`), `KLEYA_SPACE`, `KLEYA_SPACE_WS`, and `GIT_CONFIG_*` entries pointing `gpg.ssh.program` at `kleya-spaced`'s `--sign-program` (default `kleya-space-sign-commit`) and `gpg.ssh.allowedSignersFile` at `<mountpoint>/repo/.git/kleya-space/allowed_signers`.
- **`kleya space sign-commit -Y sign`** signs Git or Jujutsu commit payloads via `kleya-spaced` (reading `--space` / `KLEYA_SPACE` and `--ws` / `KLEYA_WORKSPACE`; if installing a `kleya-space-sign-commit` wrapper on `PATH`, forward `exec kleya space sign-commit --ws "${KLEYA_WORKSPACE:-$KLEYA_SPACE_WS}" "$@"`) and produces both an OpenSSH `SSHSIG` signature and a hybrid `mldsa65-ed25519` commit attestation.
- **`kleya space sign-commit -Y verify|check-novalidate|find-principals`** delegates verification operations to `ssh-keygen`.

Verify any commit's hybrid PQ attestation chain (works whether the Space is mounted locally or unmounted via `kleya-spaced worker`):

```bash
kleya space verify-commit work HEAD
kleya space verify-commit work HEAD --json
```

Exits `0` if verified, `1` if verification fails.

## Space credentials (`kleya space creds`)

Sync short-lived, interactively approved session credentials (AWS, GitHub, coding agent API keys, GCP, Azure, Cloudflare, Git identity) directly into `kleya-spaced`'s memory — locally or on a paired remote Node:

```bash
# Authorize and push credentials into local kleya-spaced (memory-only)
kleya space creds sync work --preset github --preset agent

# Push directly to a paired remote Node
kleya space creds sync work --preset github --preset aws --node dev

# Optionally also persist the root-signed SealedCredentials packet to S3
kleya space creds sync work --preset github --persist-s3

# Run a command with the workspace's active credentials injected
kleya space exec work --ws agent-1 -- gh pr status

# Immediately zeroize and revoke cached credentials
kleya space creds revoke work
kleya space creds revoke work --node dev
```

See the [Credentials Guide](credentials.md) for preset allowlists, provider bindings, and issuer signature setup.

## Offline writes, epoch fencing (exit `75`), and quarantine recovery

### Lease heartbeats and offline modes

`kleya-spaced` refreshes active workspace leases in S3 every **20 seconds** (`LEASE_HEARTBEAT_SECONDS`).

- **`strict` mode *(default)*:** If S3 is unreachable for more than **120 seconds** (`LEASE_STRICT_GRACE_SECONDS`), local writes to the leased workspace are fenced to prevent split-brain divergence.
- **`optimistic` mode:** Allows continued local writes while offline and reconciles upon reconnect; if another host took over the workspace in the meantime, your stale epoch is fenced on sync.
- **Cold reads while offline:** Return `NFS3ERR_JUKEBOX` for up to 5 seconds (`COLD_READ_JUKEBOX_SECONDS`) and fail with `NFS3ERR_IO` after 15 seconds (`COLD_READ_TIMEOUT_SECONDS`).

### Epoch fencing (`ExitCode::75`) & `ws/.quarantine/`

If another host takes over a workspace (`kleya space ws attach <space> <ws> --takeover`), S3 conditional writes (`If-Match`) reject the old holder's stale epoch with `HTTP 412 Precondition Failed`:

1. `kleya-spaced` fences the workspace immediately, switches it read-only (`ROFS`), and surfaces `Error::LeaseFenced` (**exit code `75`**) to `kleya`.
2. Any unflushed dirty local edits are preserved safely under the read-only recovery tree:
   ```text
   <mountpoint>/ws/.quarantine/<ws>@epoch-<N>/
   ```
3. To recover, inspect your quarantined files, copy or diff what you want into a freshly attached workspace, and clean up once reconciled.

See [Troubleshooting — Exit code 75 (`LeaseFenced`) recovery](troubleshooting.md#exit-code-75-leasefenced-recovery) for step-by-step recovery commands.

## Garbage collection, unmounting, and daemon lifecycle

```bash
# Preview unreachable S3 snapshots and .spack packlets without deleting anything
kleya space gc work --dry-run

# Reclaim unreachable S3 objects (acquires a short-lived writer lock)
kleya space gc work

# Flush dirty snapshots, release S3 leases, and unmount
kleya space unmount work

# Unmount while offline (skips S3 lease release) or force-unmount
kleya space unmount work --offline
kleya space unmount work --force

# Inspect or stop the per-Space kleya-spaced daemon directly
kleya space daemon status work
kleya space daemon stop work
```
