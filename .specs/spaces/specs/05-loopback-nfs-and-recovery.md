# 05 — Loopback NFSv3 Server and Split-Brain Recovery

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** spaces

`space-nfs` exposes the mounted Space to the host kernel by binding a single TCP socket on `127.0.0.1:<ephemeral>` that multiplexes ONC-RPC `MOUNT` version 3 and `NFS` version 3 without contacting `rpcbind`, serving the slices and recovery rules from [`01-domain-model.md`](01-domain-model.md) and [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md).

---

## Responsibilities

1. Serve `NFSv3` and `MOUNTv3` procedures deterministically over `127.0.0.1` with zero `unsafe` code.
2. Enforce slice write rules (`NFS3ERR_ROFS` on non-leased workspaces, published artifacts, and `repo/.git/kleya-space/allowed_signers`; `NFS3ERR_ACCES` on root `repo/` working files).
3. Keep local mounts operational across `kleyad` or `kleya-noded` restarts without returning `EIO` to local processes.
4. Bound cold-read stalls during network outages and reconcile offline edits, VCS commits, and true split-brain lease takeovers without silent data loss.

---

## NFSv3 correctness and mount parameters

- **Mount invocation.**
  - macOS (unprivileged): `mount_nfs -o vers=3,tcp,port=<P>,mountport=<P>,locallocks,nobrowse,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
  - Linux (`sudo` / unit): `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
- **Idempotent `CREATE3` `EXCLUSIVE`.** `space-nfs` persists the 8-byte `createverf3` verifier inside encrypted `redb` inode metadata so retried `open(O_CREAT | O_EXCL)` calls succeed idempotently for the same verifier and return `NFS3ERR_EXIST` for competing callers. Git and Jujutsu `.lock` files rely on this contract.
- **Weak cache consistency (`wcc_data`).** Mutating RPCs (`WRITE3`, `CREATE3`, `REMOVE3`, `RENAME3`, `SETATTR3`) return exact pre-operation and post-operation monotonic `ctime` attributes so the host NFS client invalidates directory and page caches immediately on `rename()`.
- **Local VFS locking (`locallocks` / `local_lock=all`).** On macOS `locallocks` (never `nolocks`, which causes `mount_nfs` to reject every `flock()` and `fcntl()` call with `ENOTSUP`) and on Linux `nolock,local_lock=all` execute kernel-local `flock()` and `fcntl()` locks inside the host VFS across processes sharing a single-writer workspace (`cargo`, `jj`, `sqlite`), while cross-host coordination uses S3 conditional writes.
- **Resilience to `kleyad` restarts.** When `kleyad` restarts or upgrades, `kleya-spaced` keeps its `127.0.0.1` NFSv3 socket open, serves local writes and warm reads at 0 ms, routes cold chunk reads directly to S3 `Range GET`, and automatically reconnects and re-registers `kleya/space/1` on `kleyad.sock` with jittered backoff (200 ms to 2 s).

---

## Partition degradation and recovery matrix

| Operation during outage | Behavior while cut off from S3 and peers | Behavior on recovery |
|---|---|---|
| Writes in own leased `ws/<ws>/` (`optimistic` default) | Succeed at 0 ms against encrypted local NVMe upper extents and `redb` journal | If S3 lease `epoch` is unchanged, flush `.spack` packlets then update `WorkspaceLease` via `If-Match`. If `epoch` advanced (HTTP `412`), fence local `ws/<ws>/` read-only, stop supervised `exec` child with exit code `75`, upload orphaned chunks, publish `QuarantineRecord` at `ws/.quarantine/<ws>@epoch-<old>/`, and adopt the winning epoch snapshot |
| Writes in own leased `ws/<ws>/` (`strict` mode) | Continue up to `LEASE_STRICT_GRACE_SECONDS` (120 s), then return `NFS3ERR_ROFS` and signal supervised child with exit code `75` | Same epoch check as `optimistic` |
| Any lease read or flush when the stored lease is missing or unverifiable, or does not pass this host's mark | Not applicable | The operation fails and changes nothing in the store. Local edits stay in the upper store and no `QuarantineRecord` is written, because no newer lease has won. An operator runs `kleya space recover` |
| Cold chunk `READ3` miss | Retry peers and S3; return `NFS3ERR_JUKEBOX` up to `5 s`, then fail fast with `NFS3ERR_IO` at `15 s` while keeping warm/local files responsive | Next `open()` / `read()` hydrates normally |
| `jj` commits / rebases in `ws/<ws>/` | Succeed locally; objects queue in encrypted Slice 1 outbox | Upload `.spack` objects first, then publish `refs/op_heads/<op_mac>.sealed`. `jj` 3-way merges concurrent heads on next command (`bookmark??` on colliding bookmark moves) |
| `git commit` / branch move in `ws/<ws>/` | Loose objects write locally; ref delta `(ref, old_oid, new_oid)` appends to encrypted local ref journal | Upload objects, acquire `refs/git_lock.sealed`, CAS `ref`: fast-forward if current target equals `old_oid`, else write `refs/heads/space-diverged/<branch>-<node>` |
| `artifacts/` publish | Stages locally in outbox | Upload chunks; commit canonical path if absent or identical `Blake3Digest`, else rename to `<name>.conflict-<node>` |
| `shared/` `CREATE3 EXCLUSIVE` or cross-agent `RENAME3` | Fail closed with `NFS3ERR_IO` when S3 CAS is unreachable | Normal atomic S3-backed coordination resumes |

A quarantine tree always contains every file the fenced host modified, because modified files are uploaded in full. Files it had not modified are stored as references to the snapshot it was working from. They stay readable if the host publishes its `QuarantineRecord` within 17 hours of that snapshot being replaced. After that, a garbage collection may have removed unmodified content that the winning holder no longer uses.

---

## Assumptions and open questions

**Assumptions**

- Both macOS and Linux NFSv3 clients honor `NFS3ERR_JUKEBOX` (`10008`) by backing off and retrying without marking the mount dead.

**Decisions**

- *Quarantine over silent discard.* **Preserve fenced split-brain edits under `ws/.quarantine/<ws>@epoch-<E>/`.** Protects uncommitted work when an operator triggers `--takeover` against a partitioned host that subsequently reconnects.
- *Fail-closed `/shared/` exclusive claims.* **Reject cross-agent task claims while partitioned.** Prevents two isolated agents from claiming the same external side-effect task.

**Open questions**

- (None at this stage.)
