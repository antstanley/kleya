# 05 — Loopback NFSv3 Server and Split-Brain Recovery

**Status:** Draft · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Scope:** spaces

`space-nfs` exposes the mounted Space to the host kernel through one local endpoint that multiplexes ONC-RPC `MOUNT` version 3 and `NFS` version 3 without contacting `rpcbind`: a TCP socket on `127.0.0.1:<ephemeral>` on Linux, and a `0600` Unix stream socket at `<run>/nfs/<space>.sock` inside a `0700` directory on macOS. It serves the slices and recovery rules from [`01-domain-model.md`](01-domain-model.md) and [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md) to the user running `kleya-spaced` and to no other user.

---

## Responsibilities

1. Serve `NFSv3` and `MOUNTv3` procedures deterministically over the local endpoint with zero `unsafe` code.
2. Enforce slice write rules (`NFS3ERR_ROFS` on non-leased workspaces, published artifacts, and `repo/.git/kleya-space/allowed_signers`; `NFS3ERR_ACCES` on root `repo/` working files).
3. Keep local mounts operational across `kleyad` or `kleya-noded` restarts without returning `EIO` to local processes.
4. Bound cold-read stalls during network outages and reconcile offline edits, VCS commits, and true split-brain lease takeovers without silent data loss.
5. Restrict the mount to the user running `kleya-spaced`, and stop serving when the Space is unmounted or its grant expires.

---

## NFSv3 correctness and mount parameters

- **Mount invocation.** `<token>` is the single-use export token and `<S>` is the absolute path of the macOS socket. The mount command is stopped after `OS_MOUNT_TIMEOUT_SECONDS`. The daemon creates a missing mountpoint, and mounts, reports and unmounts it by its path without symbolic links. If the mount table already lists a mount of the same Space there, which a crashed daemon can leave behind, `AttachGrant` returns `Io` with the command that removes it, and the directory is not looked at, because that could wait for a server that is gone.
  - macOS (unprivileged): `mount_nfs -o vers=3,proto=ticotsord,port=<S>,mountport=<S>,locallocks,nobrowse,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,nonegnamecache :/<space>/<token> <mountpoint>`. A socket path containing `,` is refused with `Validation` before the command runs, because `mount_nfs` splits options on commas.
  - Linux (`sudo` / unit): `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,lookupcache=positive 127.0.0.1:/<space>/<token> <mountpoint>`
- **Idempotent `CREATE3` `EXCLUSIVE`.** `space-nfs` persists the 8-byte `createverf3` verifier inside encrypted `redb` inode metadata so retried `open(O_CREAT | O_EXCL)` calls succeed idempotently for the same verifier and return `NFS3ERR_EXIST` for competing callers. Git and Jujutsu `.lock` files rely on this contract.
- **Weak cache consistency (`wcc_data`).** Mutating RPCs (`WRITE3`, `CREATE3`, `REMOVE3`, `RENAME3`, `SETATTR3`) return exact pre-operation and post-operation monotonic `ctime` attributes so the host NFS client invalidates directory and page caches immediately on `rename()`.
- **Changes made by the daemon.** A workspace appears, or gets other content, without an RPC from the kernel. The daemon stores the changed entries of a directory first and then moves its `mtime` and `ctime`, because the kernel keeps what it knows of a directory, also which names are missing, until the `mtime` moves. The mount options `nonegnamecache` (macOS) and `lookupcache=positive` (Linux) make the kernel ask again for every name that was missing. A path in a new workspace is therefore found as soon as the attach has succeeded, whoever looked for it before. What the kernel has read shortly before the change can be up to 3 seconds old (`acdirmax`, `acregmax`): a listing, attributes, permissions, or the file that a name stood for. A workspace that is attached again on the same mount can therefore seem read-only for that long, and one of its paths can fail with `ESTALE`.
- **A workspace is served once it is loaded.** The daemon builds the tree of the stored snapshot in memory and does everything else that can fail. One transaction of the local store then links the tree and deletes the content that this mount showed there before, and writes are accepted from that step on. Until then a new workspace does not exist on the mount, and one that was shown before stays read-only with its former content. If the attach fails, nothing changes on the mount and nothing of the tree is left in the local store. The daemon then releases the lease it has just taken, within `HAND_BACK_TIMEOUT` (5 s), so that other hosts need no takeover; if that fails, it is logged. So no program sees part of a workspace, and no edit can be made that the loading would replace or that no flush would store.
- **Replaced content.** Handles of deleted content return `NFS3ERR_STALE`, and inode numbers are not used again. The directory `ws/<ws>/` itself stays the same one, because programs may be inside it. Only a directory can take its place: `CREATE3`, `SYMLINK3`, `LINK3` and `RENAME3` of anything else to `ws/<ws>` return `NFS3ERR_ACCES`.
- **Releasing a workspace.** `WsRelease` first has the kernel write back the mount within `OS_UNMOUNT_TIMEOUT_SECONDS`, and fails with nothing changed if that fails. Then it makes the workspace read-only, flushes it and releases the lease. An edit made after the flush has read the tree would be deleted by the next attach, so it is refused. If the flush or the release fails, the workspace is writable again and still held, unless another host has taken it.
- **Fencing.** A fenced workspace becomes read-only at once. Then, in one step, its content as it is moves to `ws/.quarantine/<ws>@epoch-<E>/`, and the winning tree takes its place. If the winning tree cannot be read, `ws/<ws>` is not shown until the workspace is attached again. Edits made while the flush ran that found the other holder are in the local quarantine but not in the stored `QuarantineRecord`, so they last only as long as the local data.
- **Local VFS locking (`locallocks` / `local_lock=all`).** On macOS `locallocks` (never `nolocks`, which causes `mount_nfs` to reject every `flock()` and `fcntl()` call with `ENOTSUP`) and on Linux `nolock,local_lock=all` execute kernel-local `flock()` and `fcntl()` locks inside the host VFS across processes sharing a single-writer workspace (`cargo`, `jj`, `sqlite`), while cross-host coordination uses S3 conditional writes.
- **Resilience to `kleyad` restarts.** When `kleyad` restarts or upgrades, `kleya-spaced` keeps its local NFSv3 endpoint open, serves local writes and warm reads at 0 ms, routes cold chunk reads directly to S3 `Range GET`, and automatically reconnects and re-registers `kleya/space/1` on `kleyad.sock` with jittered backoff (200 ms to 2 s).
- **File size bound.** `FSINFO` advertises `maxfilesize = FILE_BYTES_MAX`. `SETATTR3`, `CREATE3` and `WRITE3` that would produce a larger file return `NFS3ERR_FBIG` and change nothing. The end offset of a write is computed with checked arithmetic.
- **Per-inode mutation ordering.** `WRITE3`, `SETATTR3` and size-setting `CREATE3` hold the lock of their inode exclusively from the check for local extents through commit. The lock is asynchronous and has a shared mode, for work that needs a file's extents to stay as they are. It is given in the order of the requests, and exists only while a request holds or awaits it, so the memory for locks follows the requests in progress and not the number of files.
  - *Hydration.* A change that needs the content of a remote file first writes all of it to local extents. The inode refers to them only from the commit of that change, which sets `has_upper_extents` in the same transaction as the new attributes. Until then the file stays remote, readers are served from the chunks, and any failure deletes the extents. A mutation whose hydration fails returns that error, `CREATE3` included, and changes nothing.
  - *Checks.* Under `meta_lock`, and before it changes anything, a mutation loads the inode again and repeats its lease, permission and `ctime` checks, because each of them can have changed while it waited for the lock or for chunks. A workspace released or fenced meanwhile gives `NFS3ERR_ROFS`, and a file removed meanwhile `NFS3ERR_STALE`. `CREATE3` also looks its name up again and starts over if the name is free or stands for another file. After `CREATE_ATTEMPTS_MAX` attempts it returns `NFS3ERR_JUKEBOX`.
  - *Removal.* A file can lose its last name through `REMOVE3`, `RENAME3` or a replaced workspace. None of them waits for its lock. They delete the inode before the extents, so whoever shares the lock and still finds the inode after reading extents has read all of them.
  - *Bytes beyond the end.* A change that fails when its inode is stored can leave extents beyond the size of the file. Before a file changes its size, or is written beyond its end, they are deleted, so a gap always reads as zeros.
  - *Lock order.* The inode lock comes before `meta_lock`, which is never held across an await. A request holds one inode lock at a time. Nothing waits between the first change of a mutation and its commit.
- **Concurrent dispatch.** Each connection serves up to `NFS_INFLIGHT_RPCS_MAX` RPCs concurrently and writes each reply as a whole record when it is ready, so replies may be out of request order and match by XID. At the limit the server stops reading from the socket. At most `NFS_COLD_RPCS_MAX` of them may wait for the store, a peer or an inode lock. A further RPC that would have to wait returns `NFS3ERR_JUKEBOX` at once and changes nothing. Warm reads and metadata calls therefore proceed however many cold reads wait. When the client closes the connection, RPCs that wait are given up and the others finish. An RPC that cannot be answered closes the connection, so that the client repeats it on another.
- **Disk space.** `FSSTAT3` reports the size of the volume holding the local store and counts cached chunks as free, and `STORE_RESERVE_BYTES` as not available. A mutation for which too little space is free evicts cached chunks, then returns `NFS3ERR_NOSPC`: a write to a file leaves `STORE_RESERVE_BYTES` free, and a change to the local database needs `STORE_RECORDS_BYTES`. A write that nevertheless finds the volume full evicts and retries once. Files can therefore be removed after writes have filled the volume. If something else fills it completely, removing files in the Space fails as well until there is room again.
- **Directory cookies.** The cookie of a `READDIR3` entry depends on its name alone, and entries are listed in the order of their cookies. A program that removes files while it lists a large directory misses none.
- **Truncation cost.** The store records each materialised upper extent in an index keyed by `(inode, extent index)` before writing the extent. Shrinking or deleting a file visits only indexed extents, so the cost follows the data stored and not the logical size.

---

## Mount access control

The owner is the effective uid of `kleya-spaced`. If the file system of the state directory gives the run directory to another uid, `AttachGrant` returns `Validation`. Four checks apply in order. The first makes the uid in a request trustworthy, because only the host kernel, root or the owner can send one.

1. **Connection owner.** The server closes a connection before reading from it unless the connecting socket belongs to uid 0 or the owner. The kernel NFS client's sockets belong to uid 0.
   - Linux: the server finds the row in `/proc/net/tcp` whose local address is the peer and whose remote address is the server. The row must be in state `ESTABLISHED` with a non-zero inode, because a closed socket is reported with uid 0. A missing row is looked up at most three times. Uid 65534 is refused, since it stands for every user whom the user namespace of the daemon does not know. After the lookup the connection must still be open, because the address of a closed one can be used again. A read error, or no answer within `PEER_LOOKUP_TIMEOUT_MS`, refuses the connection.
   - macOS: the server reads the peer credentials of the Unix socket. The `0700` directory keeps other users' processes from connecting; the kernel can still connect for another user's mount attempt, which checks 2 to 4 refuse.
2. **Single-use export token.** Each mount uses a fresh random token of `EXPORT_TOKEN_BYTES`, written as lowercase hex in the export path. `MNT` succeeds once, for exactly `/<space>/<token>`, compared in constant time. Every other `MNT` returns `MNT3ERR_ACCES` and leaves the token unused. `EXPORT` and `DUMP` return empty lists; `UMNT` and `UMNTALL` succeed and change nothing. The token can appear in process arguments and the mount table, which is safe once it has been used. Before that, `MNT` alone does not tell who mounts: Apple's kernel sends it as uid 0 for every user, and what follows as the mounting user. The first `GETATTR`, `FSINFO`, `FSSTAT` or `PATHCONF` on the root handle therefore settles for whom the token was used. If its uid is neither 0 nor the owner, it returns `NFS3ERR_ACCES`, so that user's mount fails, and the token can be used again. Otherwise the token stays used up. An `AttachGrant` whose own `MNT` arrives between the two requests of such a mount fails with `Io` and can be repeated.
3. **Activation gate.** Until the mount command exits successfully, the server answers only `NULL`, `MNT`, and `GETATTR`, `FSINFO`, `FSSTAT` and `PATHCONF` on the root handle from uid 0 or the owner. From any other uid these four return `NFS3ERR_ACCES`. Any other `NFSv3` procedure returns `NFS3ERR_JUKEBOX`, which puts off system services that look at a new mount at once. If the command fails or times out, the server closes and `AttachGrant` returns `Io`. A first attach then removes the run directory; mounting an existing Space again keeps it and leaves the Space unmounted.
4. **Request credential.** `AUTH_SYS` is required for every procedure except `NULL`.

| Credential | Result |
|---|---|
| Owner uid | Full access, subject to slice rules |
| Any other uid, including 0 when the owner is not root | `GETATTR`, `FSINFO`, `FSSTAT` and `PATHCONF` succeed; `ACCESS` succeeds with an empty permission mask; everything else returns `NFS3ERR_ACCES` |
| Malformed `AUTH_SYS` | RPC `MSG_DENIED`, `AUTH_ERROR`, `AUTH_BADCRED` |
| Any other flavor | RPC `MSG_DENIED`, `AUTH_ERROR`, `AUTH_TOOWEAK` |

`MNT` accepts uid 0 or the owner. No parse failure yields a uid. The metadata procedures stay open to root because mounting, unmounting and `statfs` use them.

**File handles.** A handle is 32 bytes: the 8-byte inode number and a 24-byte keyed `BLAKE3` tag under a random key held by one server instance. A wrong length returns `NFS3ERR_BADHANDLE`; a wrong tag returns `NFS3ERR_STALE`. Handles are unforgeable but not secret, since both operating systems can show a mount's root handle to other local users. Possession of a handle therefore grants nothing.

**Ownership and modes.** Every object belongs to the owner's uid and gid. `CREATE3`, `MKDIR3` and `SYMLINK3` ignore requested ownership. `SETATTR3` accepts a uid or gid equal to the current value and otherwise returns `NFS3ERR_PERM` without applying any attribute; `PATHCONF` reports `chown_restricted = true`. Modes are masked to `0o1777` in every mutation, when a snapshot is hydrated and when one is written, so setuid and setgid bits never enter or leave a Space.

**Connection bound.** At most `NFS_CONNECTIONS_MAX` accepted connections are served; later ones are closed. An accept error is logged and retried after `NFS_ACCEPT_RETRY_DELAY_MS`.

---

## Teardown and grant expiry

A server instance moves through `AwaitingMount`, `Claimed` (token used), `Mounting` (used for the owner or root), `Active` and `Revoked`. It never moves backwards, except from `Claimed` to `AwaitingMount` when the token was used for another user. A `Revoked` server returns `NFS3ERR_STALE` to every `NFSv3` procedure except `NULL` and touches no stored data.

`kleya space unmount`, `kleya space daemon stop`, a termination signal, grant expiry and revocation run the same steps in the same order:

1. **Write back and unmount.** Ask the kernel to write back the mount's dirty pages, then run the operating system's unmount command, both within `OS_UNMOUNT_TIMEOUT_SECONDS`. If nothing is mounted there any more, the step succeeds. The server still accepts the owner's writes, and the leases are still held.
2. **Stop serving.** Cancel the requests that wait for a remote chunk or for an inode lock, none of which has changed anything, let the others finish, and close the listener and every connection. From here on nothing can change the tree.
3. **Flush.** Flush every leased workspace and confirm each commit (see [Flush](03-sparse-storage-and-s3.md#flush)).
4. **Release.** Release the leases and delete this host's `peers/<endpoint_mac>.sealed`.
5. **Lock.** Zeroize `k_local` and every other key, except what a suspended Space keeps (see below).

| Cause | What differs |
|---|---|
| `unmount`, `daemon stop` | If step 1 fails, for example because the mountpoint is busy, the command returns `Io` and nothing has changed: the Space is mounted and writable, and holds its leases. If step 3 or 4 fails, the command returns that error and the Space stays attached but not mounted, with its remaining leases, keys and local data. The command can be repeated, or the Space mounted again. After step 5 the run directory is deleted and the daemon exits. An `AttachGrant` that arrives in between returns `Io` and mounts nothing |
| `unmount --offline` | Steps 3 and 4 are skipped. Unflushed edits and commit attestations not yet stored are discarded, and the stored leases still name this host |
| `--force`, termination signal | If step 1 fails, the server becomes `Revoked` once requests in progress have ended as in step 2, and the mountpoint is force-unmounted (`umount -f` on macOS, `umount -f -l` on Linux) within the same limit. In place of closing at once, the server answers `NFS3ERR_STALE` for at least `NFS_REVOKE_DRAIN_SECONDS`, while the later steps run, so that processes that use open files in that time fail instead of hanging. Errors in steps 3 and 4 are logged and do not stop the teardown |
| Grant expiry, or a revocation of this host's grant | Before step 1, `AttachSubkeys`, S3 and session credentials and commit-signing keys are zeroized, and a new ML-KEM-768 key pair takes the place of the daemon's old one, which is zeroized too. Steps 3 and 4 are skipped, because an ended grant can authorise no record. A failure of step 1 is handled as with `--force`, except that the revoked server keeps answering until the Space is attached again or the daemon exits. After step 5 the Space is suspended and the daemon keeps running |

A `kleyad` that does not answer holds up a teardown for at most 4 seconds, because it closes the sessions of a Space by itself once their registration ends. On a Node, systemd kills a stopped daemon after `SPACE_STOP_TIMEOUT_SECONDS` (90 s), at least half of which is left for step 3. Edits that are not flushed by then are lost. Suspending a Space stores nothing in the bucket, so it needs none of that time: edits that have to go to quarantine go there with the first flush after the Space is attached again. An `AttachGrant` that waits while the daemon ends is refused with `io`, and the presence that it has stored is deleted. Steps with nothing to do are skipped, such as steps 1 and 2 for a Space attached without a mountpoint or already unmounted. Three losses remain. If the flush of a workspace fails during a forced unmount or after a termination signal, its edits since its last confirmed flush are deleted with the local data. The daemon flushes a workspace only when it is released, unmounted or found to be taken, so these are usually all edits since it was attached. The teardown still counts as successful. Only the daemon's log on stderr reports the loss, and a daemon that `kleya space mount` has started keeps no log. If a mount is forced, data that the kernel has not written back within the limit of step 1, or that is written after it, is not stored. After a grant expires, a write that needs a remote chunk missing from the local cache fails, as every cold read then does. A program that leaves a file open and idle until the revoked server has closed waits when it next uses or closes that file, until the program is killed, because the kernel then asks a server that is gone.

- **Suspended Space.** Edits not yet flushed survive for as long as the daemon runs. Besides its configuration and the previous mountpoint, the daemon keeps only this:

  | Kept | Why |
  |---|---|
  | The encrypted run directory and `local_disk_salt_32b` | They hold the edits and, with `k_local_root` from a new grant, give `k_local` again |
  | The lease list, with the epoch, `updated_at`, ETag and carry set of each workspace | The next flush continues from them |
  | The daemon's member signing key | `EnrollInfo` names it, and the daemon recognises its own stored leases by it. Without a live grant, nothing it signs is accepted |
  | The new ML-KEM-768 key pair | A new `AttachGrant` is sealed for it. It opens nothing that was sealed before the suspension |

  A valid `AttachGrant` for the same `SpaceId` derives `k_local` again and verifies it against the stored root inode. A failed verification returns `Unauthorized` and leaves the directory intact. So does an `AttachGrant` that was sealed for the old key pair; repeating the command fetches the new one. `Unmount` of a suspended Space that still lists leases returns `GrantExpired` unless `--force` or `--offline` is given, because completing it discards unflushed edits. A termination signal discards them too, and the daemon logs each workspace. After a revocation, the same rules apply with `GrantRevoked` in place of `GrantExpired`, and the daemon keeps and drops the same keys. Because its ML-KEM-768 key pair is new, it can open no delivery in an access record that it received earlier. A suspended Space does not poll the access record. Only a new grant from the owner resumes it. Its workspaces have been released meanwhile, so the edits kept locally are then flushed into quarantine as described under **Workspaces already held.** Until a new grant arrives they cannot be stored, and they are lost when the daemon exits.
- **Mounting again.** An `AttachGrant` for a suspended or unmounted Space mounts it at the requested mountpoint, or at the previous one if none is given, with a new server, token and handle key. Workspaces in the lease list are writable again with their local trees.
- **Workspaces already held.** Attaching a workspace that the daemon already holds, by `AttachGrant` or `WsAttach`, never hydrates it: the local tree, epoch and carry set stay as they are, and a new lease mode is recorded by the next flush. The daemon reads the stored lease. If another host has taken the workspace, the daemon flushes at once, which fences the workspace, moves the local tree to quarantine and returns `LeaseFenced`. A lease that this daemon released itself, although the release seemed to fail, does not count as taken: the next flush attaches the workspace again. A held workspace that is not named in the request is settled in the same way by its next flush.
- **Narrower grants.** A held workspace that a new grant does not permit becomes read-only and loses its commit-signing key. It stays in the lease list with its unflushed edits until a grant permits it again or it is discarded with `--force` or `--offline`.

Refreshing a grant before it expires changes neither the mount nor the token. An attach without a mountpoint opens no NFS endpoint.
---

## Partition degradation and recovery matrix

| Operation during outage | Behavior while cut off from S3 and peers | Behavior on recovery |
|---|---|---|
| Writes in own leased `ws/<ws>/` (`optimistic` default) | Succeed at 0 ms against encrypted local NVMe upper extents and `redb` journal | If S3 lease `epoch` is unchanged, flush `.spack` packlets then update `WorkspaceLease` via `If-Match`. If `epoch` advanced (HTTP `412`), fence local `ws/<ws>/` read-only, stop supervised `exec` child with exit code `75`, upload orphaned chunks, publish `QuarantineRecord` at `ws/.quarantine/<ws>@epoch-<old>/`, and adopt the winning epoch snapshot |
| Writes in own leased `ws/<ws>/` (`strict` mode) | Continue up to `LEASE_STRICT_GRACE_SECONDS` (120 s), then return `NFS3ERR_ROFS` and signal supervised child with exit code `75` | Same epoch check as `optimistic` |
| Any lease read or flush when the stored lease is missing or unverifiable, or does not pass this host's mark | Not applicable | The operation fails and changes nothing in the store. Local edits stay in the upper store and no `QuarantineRecord` is written, because no newer lease has won. An operator runs `kleya space recover` |
| Cold chunk `READ3` miss | Retry peers and S3. On Linux return `NFS3ERR_JUKEBOX` on failure during the first `5 s`, and from then on hold the reply; on macOS hold it from the start. Return `NFS3ERR_IO` at `15 s`. Other RPCs on the connection stay responsive | Next `open()` / `read()` hydrates normally |
| `jj` commits / rebases in `ws/<ws>/` | Succeed locally; objects queue in encrypted Slice 1 outbox | Upload `.spack` objects first, then publish `refs/op_heads/<op_mac>.sealed`. `jj` 3-way merges concurrent heads on next command (`bookmark??` on colliding bookmark moves) |
| `git commit` / branch move in `ws/<ws>/` | Loose objects write locally; ref delta `(ref, old_oid, new_oid)` appends to encrypted local ref journal | Upload objects, acquire `refs/git_lock.sealed`, CAS `ref`: fast-forward if current target equals `old_oid`, else write `refs/heads/space-diverged/<branch>-<node>` |
| `artifacts/` publish | Stages locally in outbox | Upload chunks; commit canonical path if absent or identical `Blake3Digest`, else rename to `<name>.conflict-<node>` |
| `shared/` `CREATE3 EXCLUSIVE` or cross-agent `RENAME3` | Fail closed with `NFS3ERR_IO` when S3 CAS is unreachable | Normal atomic S3-backed coordination resumes |
| The host is cut off from the store and its grant is revoked | Reads and local writes go on until the store can be reached or the grant expires. Nothing the host stores after `revoked_at` counts | On the first read of the access record the Space is suspended, with its unflushed edits kept locally |

A quarantine tree always contains every file the fenced host modified, because modified files are uploaded in full. Files it had not modified are stored as references to the snapshot it was working from. They stay readable if the host publishes its `QuarantineRecord` within 17 hours of that snapshot being replaced. After that, a garbage collection may have removed unmodified content that the winning holder no longer uses.

---

## Assumptions and open questions

**Assumptions**

- NFSv3 clients on macOS and Linux send multiple outstanding RPCs on one connection and accept replies in any order. Measured with one `READ` held for 3 s and over 10,000 reordered replies, neither client reported an error or connected again. Linux kept up to 222 requests outstanding, and macOS up to 46, which is below `NFS_COLD_RPCS_MAX`.
- Both clients answer `NFS3ERR_JUKEBOX` (`10008`) by repeating the request, and the application sees only a delay. Linux repeats every 5 s. macOS repeats after 4 s, 8 s and 16 s.
- The host kernel reports the calling user's uid in `AUTH_SYS`, and the uid of the user who opened the file for delayed writes.
- Root on the host is trusted. The credential policy keeps root-owned services out of a Space by default; it does not contain a hostile root user.
- `/proc/net/tcp` lists loopback connections of the server's own network namespace on supported Linux hosts. Where it does not, mounting fails and access is not widened.
- The macOS client behaves as Apple's published NFS client source shows. The `macos` job of [`08-testing.md`](../../08-testing.md#ci-matrix) checks this on each supported release.

**Decisions**

- *Quarantine over silent discard.* **Preserve fenced split-brain edits under `ws/.quarantine/<ws>@epoch-<E>/`.** Protects uncommitted work when an operator triggers `--takeover` against a partitioned host that subsequently reconnects.
- *Remote until the commit.* **Let a hydrated file count as local only once the change that needed it is stored.** A refused or failed change then leaves the file as it was, and no flush uploads content that nobody has edited. The cost is that the next change writes the extents again, from cached chunks.
- *Fail-closed `/shared/` exclusive claims.* **Reject cross-agent task claims while partitioned.** Prevents two isolated agents from claiming the same external side-effect task.
- *Identify the connecting socket.* **Check the socket owner through `/proc/net/tcp` on Linux and Unix peer credentials on macOS.** A TCP peer has no kernel-verified identity, and handles and tokens can be seen by other local users, so neither can stand in for one.
- *Refuse root's file operations.* **Treat uid 0 like any other non-owner.** Indexers, backup agents and other root services do not read decrypted Space contents without the owner choosing it.
- *Unmount before the flush.* **Use one order for every teardown, and flush only what the kernel has finished writing.** Flushing first would miss pages still in the kernel's cache and would release leases before finding the mountpoint busy. The cost is that a failed flush leaves the Space unmounted, though still attached.
- *Ask again for missing names.* **Turn off the kernel's cache of missing names, and keep its other caches.** Shorter attribute limits would only shorten the time in which a file that has just been attached is reported as missing. The cost is one local request for each look at a name that does not exist.
- *Suspend on grant expiry.* **Unmount and drop the local key, but keep the encrypted store.** Access ends with the grant, and unflushed edits remain recoverable by re-attaching. The ML-KEM-768 key is replaced and not kept, because key bundles sealed for it would give the dropped keys back.
- *Unix socket on macOS.* **Serve macOS mounts over a Unix socket and not TCP.** Any local user can read a mount's root handle there, so a token and unforgeable handles alone do not separate users over TCP. Unix sockets provide kernel-verified peer credentials without `unsafe` code or parsing another tool's output.
- *Keep the token and gate.* **Retain both behind the connection check.** They stop another user's mount attempt from obtaining a handle on macOS, where the kernel connects as uid 0 for any user, and they cost one comparison and one state check.
- *Silent mode masking.* **Clear setuid and setgid bits without an error.** Archive and copy tools request them routinely and continue to work.
- *Writes until the unmount ends.* **Keep accepting the owner's writes for the length of step 1 after a grant expires.** They reach only the local encrypted store, and refusing them would lose data already written by the user's programs. By then no key is left that opens stored records, and the signing key has no live grant.
- *Hold replies on macOS.* **Make a cold read wait in the server instead of returning `NFS3ERR_JUKEBOX`.** Because Apple's client doubles its interval, a read put off for 15 s ended up to 16 s after its chunk was there. Held replies are answered at once, and its few outstanding requests stay within `NFS_COLD_RPCS_MAX`.
- *No error codes of their own.* **Use `Io` and `GrantExpired`.** Both already carry the right exit codes and remediation.

**Open questions**

- After a crash, a Linux kernel mount keeps retrying its old port, which another local process could bind. So does a mount that was forced while a process had a file open, until that process ends. Recording the mountpoint and force-unmounting it when `kleya-spaced` next starts would shorten that window. On macOS the directory of the socket belongs to the owner.
- Should flushing stream large files? A flush reads a whole file into memory by its logical size, so a sparse file near `FILE_BYTES_MAX` can exhaust memory.
- Another local user can slow new connections on Linux by opening many of their own, since each needs an owner lookup. Is a limit on refused connections worth adding? An established mount is unaffected.
