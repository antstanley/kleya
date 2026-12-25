# 02 — Logical Namespace and Version Control Semantics

**Status:** Draft · **Date:** 2026-12-25 · **Owner:** Ant Stanley · **Scope:** spaces

Every host mounts a Space as a single directory tree divided into the four consistency slices defined in [`01-domain-model.md`](01-domain-model.md) (see [`00-overview.md`](00-overview.md) for system shape). Slice rules align filesystem operations with Jujutsu (`jj`) and Git (`git`) on-disk invariants so concurrent multi-geo agents avoid lock contention and repository corruption.

---

## Responsibilities

1. Route every path inside the mount to one of four deterministic slice types (`UnionCas`, `Coord`, `LeasedWorkspace`, `LocalScratch`).
2. Maintain a headless backing repository under `repo/` shared by all workspaces under `ws/<workspace>/`.
3. Keep platform-specific build outputs and local secrets isolated to the host that created them.
4. Expose intentional cross-machine outputs under `artifacts/` and lightweight coordination files under `shared/`.

---

## Directory layout and slice routing

```text
<mount-root>/
├── repo/                              # Headless repository (no root working copy)
│   ├── .git/
│   │   ├── objects/                   # Slice 1: UnionCas
│   │   ├── refs/                      # Slice 2: Coord (each host has its own)
│   │   │   └── remotes/space/<ws>/    # What other hosts contribute (written by kleya-spaced)
│   │   ├── packed-refs                # Slice 2: Coord (each host has its own)
│   │   ├── config                     # Slice 2: Coord (each host has its own, with managed guardrails)
│   │   ├── kleya-space/allowed_signers # Slice 2: Coord (read-only synthesized OpenSSH allowed_signers)
│   │   └── worktrees/<ws>/            # Slice 3: LeasedWorkspace(<ws>)
│   └── .jj/
│       └── repo/
│           ├── store/                 # Slice 1: UnionCas (git_target -> ../../../.git)
│           ├── op_store/              # Slice 1: UnionCas
│           ├── index/                 # Slice 1: UnionCas
│           ├── workspace_store/       # Slice 2: Coord (relative ../../../ws/<ws> map)
│           └── op_heads/heads/        # Slice 2: Coord (OR-Set union)
├── ws/
│   ├── <ws>/                          # Slice 3: LeasedWorkspace(<ws>)
│   │   └── target/, node_modules/...  # Slice 4: LocalScratch (.spaceignore)
│   └── .quarantine/<ws>@epoch-<E>/    # Read-only fenced recovery trees
├── artifacts/                         # Slice 1: UnionCas (publish-once outputs)
│   └── .ws/<ws>/                      # What other hosts contribute (read-only)
└── shared/                            # Slice 2: Coord (blackboard)
    └── claims/                        # One ClaimRecord for each file (task claims)
```

Direct working-tree file creation at `repo/` outside `.git/` and `.jj/` returns `NFS3ERR_ACCES`. All checkouts reside under `ws/<ws>/`.

Nothing can be created in the mount root and in `ws/` either (`NFS3ERR_ROFS`). The mode and the times of these directories, `repo/`, `repo/.git/`, `repo/.git/worktrees/`, `repo/.jj/` and `repo/.jj/repo/` can be set all the same, because `cp` sets those of the directory that it copies into and fails if it cannot. They stay on the host and decide nothing.

`repo/.git` is an empty bare repository from the first mount on, so that a host can receive commits before a program on it has made any. Its `info/exclude` has the pattern `._*`.

**Extended attributes of macOS.** NFSv3 has none, so the macOS client keeps those of `<name>` in a file `._<name>` beside it, and renames and removes that with the file. For the server it is a file like any other. In a workspace it is stored and moves with it, so the attributes do too. In `artifacts/` it is published when it is renamed with its file. In `repo/` it stays on the host, except in the directory of a worktree, and in `shared/` as well. Git and `jj` do not add it by themselves because of `info/exclude`, which stays on each host. The mount root, `ws/`, `repo/` and `shared/claims/` cannot hold such files, so attributes cannot be set on what is directly in them, such as `ws/<ws>/` itself.

**What is published.** `kleya-spaced` publishes `ws/<ws>/`, except `LocalScratch` paths. From `repo/` and `artifacts/` it publishes a [contribution](#contributions) with each workspace that the host leases. Each file in `shared/claims/` is a stored record that every host sees, as described [below](#coordination-in-shared). The rest of `shared/` stays on the host that wrote it, and so does what a contribution leaves out. An area is **unpublished** while it holds a change that no confirmed snapshot has, except for changes that a contribution leaves out without naming them, such as reflogs. The local store of a Space with an unpublished area is [retained](05-loopback-nfs-and-recovery.md#retained-local-store) when the Space is unmounted. `kleya space status`, `unmount` and `kleya terminate` name these areas, and `ws release` warns if `repo/` is one.

---

## Contributions

A contribution is what the snapshot of a workspace holds beside its files, in the [`linked_tree`](01-domain-model.md#entities) of its `SnapshotHeader`. It has the authority, the confirmation and the protection from garbage collection that the workspace has. Hosts do not merge each other's branches: each shows what the others contribute under the name of the workspace.

| Part of `linked_tree` | Content | Carried by |
|---|---|---|
| `worktree/` | The files in `repo/.git/worktrees/<ws>/`, except `*.lock`, `config.worktree`, `modules/`, `gitdir` and `commondir` | Every leased workspace |
| `head` | Current commit: the working-copy commit of a `jj` workspace, or else the one that is checked out in the Git worktree | Every leased workspace |
| `repo/.git/objects/` | Every Git object that was made on this host, and those of other hosts that its refs, `head` or index need, or a merge, rebase or similar operation that has not ended | Every leased workspace |
| `repo/.git/packed-refs` | The Git branches and `jj` bookmarks of this host, and the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc` | One workspace |
| `repo/.jj/repo/` | `store/`, `op_store/`, `op_heads/` and the `type` files, without the index | One workspace |
| `artifacts/` | The published files of this host in `artifacts/`, without `.ws/` | One workspace |

The one workspace is the first by name that the host leases, its grant permits, and no other host has taken. When that changes, the last one keeps its part until the snapshot of the new one is confirmed. A workspace that was [taken over](#contributions) has it too until then, because the branches that came with it are in no other snapshot of this host. A host that leases no workspace contributes nothing until it leases one.

- **What stays.** Tags, stashes, notes, remote-tracking refs, reflogs, hooks and Git config do not leave the host. A branch named `head` or below `head/` does not either, because `space/<ws>/head` is the current commit. `kleya space status` lists under `local_only` what cannot be made again elsewhere, such as tags, stashes, configured remotes, and the `config.worktree` and submodule repositories of a worktree, at most `LEFT_OUT_NAMES_MAX` names.
- **Artifacts are published by a rename.** A file in `artifacts/` is contributed once it was renamed into place, because one that is written directly to its path may be incomplete. Until then, it stays on its host, as symbolic links do. `status` lists such files under `local_only`, again at most `LEFT_OUT_NAMES_MAX`, and `artifacts/` is an unpublished area. The two kinds of [names that no artifact has](#local-scratch-slice-4-and-artifacts-slice-1) are neither contributed nor listed, also if one is the second name of a published file.
- **Repositories that cannot be shared.** One with `reftable` refs, SHA-256 objects or `objects/info/alternates`, or that is a partial or shallow clone, stays on its host with everything in it. `status` gives the reason.
- **One moment.** The files, the refs and the names of objects come from the same read transaction as the files of the workspace. Git and `jj` write objects first and replace refs by renaming, so every captured ref has its objects. Git and `jj` are asked about captured commits and operations by name, after the capture and without a lock. They read through the mount, for at most `CONTRIBUTION_TOOL_TIMEOUT` in all.
- **`jj`.** The daemon reads the working-copy commit and the bookmarks with `--ignore-working-copy` and `--at-operation`, once for each operation head, because `jj` would otherwise merge the heads and write an operation. This needs `jj` 0.39.0 or newer. With an older one, or none, bookmarks stay on this host, and `status` says so. The operations are contributed all the same, so that a workspace of `jj` can go through a host without it. The bookmarks are read in any workspace of `jj` if the one that carries them is not one. The sides of a conflicted bookmark are contributed as `<name>` and `<name>-<first 8 digits of the commit>`.
- **A failure stops no edit.** If the contribution cannot be built or stored, the files of the workspace are flushed all the same. The snapshot then has the contribution of the last one, `status` shows the error, and the daemon tries again as after a [failed flush](03-sparse-storage-and-s3.md#flush). A contribution whose list of files does not fit into a [snapshot](01-domain-model.md#identifiers-and-named-limits) is such a failure. `git gc` packs loose objects and ends that.

**What other hosts see.** Every host with the Space mounted shows the contributions of all workspaces that it does not hold itself:

| Contributed | Shown on other hosts |
|---|---|
| Branch or bookmark `<branch>` | `refs/remotes/space/<ws>/<branch>` |
| Current commit | `refs/remotes/space/<ws>/head`, so work without a branch is visible too |
| Artifact `<key>` | `artifacts/.ws/<ws>/<key>`, read-only |

A branch and a workspace may have the same name. `refs/remotes/space/` belongs to `kleya-spaced`, which replaces what programs change there. Nothing else in a snapshot is used, whatever a writer puts into it: no hook, config, tag or other ref of another host.

- **When.** A host looks for changed leases when it mounts the Space, when it attaches a workspace, when a peer announces a snapshot, and every `SHARED_POLL_SECONDS`. It lists `leases/` and reads only records whose ETag has changed. What cannot be applied is tried again after 30 seconds, then after twice as long each time, up to 10 minutes. The kernel may show the older state for up to three seconds more.
- **Objects are checked first.** Git returns an object with the wrong content without an error. So the daemon downloads each contributed object in the background, checks that its content matches its name, and only then puts it into `repo/.git/objects/`. Packs go through `git index-pack`, which builds the index anew. An object that was made to share its SHA-1 name with another fails as well. An object or a pack that fails is left out. If it fails because of this host, for example because its disk is full, everything is tried again instead. Objects and packs larger than `CONTRIBUTED_OBJECT_MEMORY_BYTES` are downloaded on their own, while the host goes on to apply other contributions. Until they are there, `status` says so, and the branches that need them keep the last shown value.
- **Then the refs.** A branch is shown only if every object it leads to is there. Otherwise the last shown value stays, and `status` reports the missing one. Refs, artifacts and the note of what was applied change in one transaction. If Git holds a lock on one of the refs, the change waits for the next attempt.
- **Merging** `space/<ws>/<branch>` is an ordinary Git merge without a fetch. With `jj`, run `jj git import` first. The merged objects become part of the contribution of the host that merged them, which therefore does not depend on the other one.

**Moving a workspace.** The next holder takes the contribution over as its own, in one transaction after the objects are there:

- The state in the worktree directory is replaced, except what stays on each host, so branch, index and an unfinished merge or rebase go on where they were. `gitdir` and `commondir` are written by each host itself.
- Branches and bookmarks become branches of this host. A branch that only the last holder has changed moves, also by a rewrite or deletion, and so does one whose new value contains the local one. A branch counts as deleted only if the contribution has a list of branches, and this host contributed the branch with the same workspace before. One whose commits are missing stays as it is here. If both have changed it differently, or it is checked out in another workspace of this host, the local value stays and the contributed one is kept at `refs/heads/space-diverged/<branch>-<endpoint_short>`. If the branch of the workspace then has another value than the index and the files are from, the worktree's `HEAD` is detached at that commit.
- `jj` operations are added. Their heads replace those of this host only if they contain them. `jj` cannot be relied on to merge the others: two operations that rebase in opposite directions can leave its repository unusable. In that case the operations of this host stay, `status` says so, and the work goes on in a new `jj` workspace from the contributed branches. If none of them leads to the current commit of the workspace, that becomes `refs/heads/space-diverged/<ws>-<endpoint_short>`.
- The artifacts are published on this host too. One whose path has another content here becomes `<name>.conflict-<endpoint_short>`, and the next one `<name>.conflict-<endpoint_short>-2`. If this host has a file where the contribution has a directory, the directory gets such a name. A name that would be longer than 255 bytes loses its end before the suffix. Such copies can be deleted, unlike other published artifacts.

`status` lists the kept branches and artifacts until they are deleted. `kleya space ws attach` waits up to 8 seconds for the takeover, which otherwise ends in the background. Until it has ended, snapshots of the workspace repeat the contribution unchanged, so nothing is lost if this host stops or gives the workspace back.

A host that lost a workspace keeps its refs and objects, and contributes them through the next one that it leases. The [quarantine](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) has them as well.

---

## Coordination in `shared/`

**Outside `shared/claims/`.** Exclusive and guarded creation, `mkdir`, `symlink`, `link`, rename and removal return `NFS3ERR_IO` while the host is [offline](05-loopback-nfs-and-recovery.md#lease-heartbeats-and-offline-limits). While it is online they are decided by this host alone, so two hosts can both succeed. Only a claim is decided for all hosts.

**Claims.** `shared/claims/` is a flat directory, always present, in which every writer, limited to workspaces or not, can claim a task by creating a file exclusively. Each file is one `ClaimRecord`. Its `workspace` is the one that the host leases, the first by name if there are several, or, if it leases none, the first in its grant. It is `null` for a host with an unlimited grant and no lease. A later change keeps it. Subdirectories, links, renames and names that are not a `ClaimName` return `NFS3ERR_PERM`. Content beyond `CLAIM_BYTES_MAX` returns `NFS3ERR_FBIG`. Modes and times are accepted and not stored. The name `claims` itself cannot be created, removed or renamed in `shared/`, nor can `shared/`. If the local store has an entry `shared/claims`, which only an earlier version can have made, the daemon renames it to `shared/claims.local`, or `shared/claims.local-2` and so on if that is taken, when it opens the store.

- **Create.** The record is written with `If-None-Match: "*"`, or with `If-Match` over one that no longer counts, before the call returns. One host wins and the others get `NFS3ERR_EXIST`. Before it answers a `CREATE3` with that, the daemon reads the record in the bucket. Creation fails with `NFS3ERR_IO` while the store cannot be reached or if it has not answered within `CLAIM_TIMEOUT_SECONDS`, with `NFS3ERR_DQUOT` at `CLAIMS_PER_WORKSPACE_MAX`, and with `NFS3ERR_ACCES` for a reader. The reply is held back for that time on every platform.
- **Creations that fail.** Before the daemon sends a claim, it notes the digest of the record in the encrypted local store, and it deletes the note before it answers. If the answer of the store is lost, the daemon reads the object back and recognises its own record by the digest. If it cannot find out in time, the program gets `NFS3ERR_IO` and the note stays. The daemon then releases that claim when it next reaches the store, also after a crash, since nobody knows of it. An unmount first waits for the changes that are under way and releases such claims, which takes at most `CLAIM_TIMEOUT_SECONDS` in all. The release has the condition of the creation, so a late creation cannot take effect after it. A forced unmount of a store without edits deletes the note, and the claim then lapses with its grant. A crash after the note is deleted and before the client has the answer leaves the claim held.
- **Repeated calls.** NFS clients repeat a call whose answer they have missed. A creation with the same `createverf3` gets the file of the first one. If the client's connection ended while the daemon waited for the store, the daemon goes on, and a guarded creation or a removal that follows gets the outcome of the first one. It never gets the outcome of a call that another program still waits for. A claim that nobody asks for again within `CLAIM_REPEAT_LIMIT`, or before an unmount, is released.
- **Change and release.** Writes replace the content with `If-Match`. Removing the file writes `state = "released"`. If another host has the name by then, the removal fails with `NFS3ERR_NOENT` or `NFS3ERR_IO`. It never fails with `NFS3ERR_STALE`, after which a client looks the name up again and would remove the other host's claim. A limited writer can do either only to a claim of a workspace in its grant, and otherwise gets `NFS3ERR_ACCES`. A writer with an unlimited grant can do so to any claim, for example after an agent has failed.
- **Lapse.** A claim counts while it is `held` and its grant is live and not revoked, by the store's time. Between its requests the daemon estimates that time, so before it replaces a claim that has lapsed it reads the record and the time again. The grant is that of the host that stored the claim last. A record that cannot be verified does not count. Requests of a host whose grant has ended fail with `NFS3ERR_ACCES`, also those that were under way. The daemon signs its claims again when it receives a new grant. Work that outlasts a grant needs a new one before the old expires, or the task can be claimed by another agent.
- **Expiry.** A claim that no longer counts disappears from the directory at once. `kleya space gc` deletes its record after `CLAIM_RETENTION_SECONDS`, and the name stays available throughout. A write over a record that is `CLAIM_REUSE_LOCK_SECONDS` old or older first takes `refs/git_lock.sealed`, so that a collection cannot delete the new claim in place of the old one, and reads the record back before it releases the lock. If it is not known whether that write succeeded, the record is read back under the lock again before the program is told. While a collection holds the lock, that write waits, and it returns `NFS3ERR_IO` after `CLAIM_TIMEOUT_SECONDS`.
- **What other hosts see.** A daemon lists `refs/claims/` when it attaches, when the store can be reached again and every `SHARED_POLL_SECONDS`, and reads the records whose ETag has changed. The directory can therefore be that much out of date, but nothing succeeds because of it. A claim that another host has released can still look taken for that long, because the client's kernel finds the file and does not send a `CREATE3`. A file has a new inode number whenever its name is claimed anew, and its times are those of the claim. At most `CLAIMS_SHOWN_MAX` claims are shown, not counting the host's own, and others follow as soon as there is room. Of more than `CLAIM_RECORDS_MAX` records, only those already shown and those stored last are looked at. A claim that is not shown still stops others from claiming its name.
- **Replacement by another workspace.** Daemons keep these rules, but an agent that uses its bucket access directly can overwrite another's claim with one of its own. Other hosts cannot tell this from a claim made after a release that they did not see, so they show what is stored. A daemon that finds its own claim replaced logs the author.

---

## Jujutsu (`jj workspace`) mechanics

Initializing a Jujutsu workspace (`ws/<ws>/`) writes `ws/<ws>/.jj/repo` containing the relative byte string `../../../repo/.jj/repo` (resolved relative to `ws/<ws>/.jj/`, with `repo/.jj/repo/store/git_target` pointing to `../../../.git`), registers `../../../ws/<ws>` in `repo/.jj/repo/workspace_store/`, and creates `ws/<ws>/.jj/working_copy/` inside Slice 3 (`LeasedWorkspace(<ws>)`).

- Working-copy lock files (`working_copy.lock`), `checkout`, and `tree_state` remain private to `<ws>`'s single-writer lease.
- Commits, trees and blobs in `repo/.git/objects/` reach every host as [contributions](#contributions). `repo/.jj/repo/store/` and `op_store/` only move with a workspace, and `jj` rebuilds `repo/.jj/repo/index/` on each host.
- Each host has its own operation heads in `repo/.jj/repo/op_heads/heads/`. Bookmarks of other hosts are read from their operations and shown as Git refs, because `jj` does not export them to Git by itself in this layout. The formats for sharing operation heads, `refs/op_heads/<op_mac>.sealed` with an `OpHeadRecord` and `AnnounceOpHeads`, are specified, but nothing writes them yet.

---

## Git (`git worktree`) mechanics

When Git worktrees are enabled on a Space (`--vcs git` or `--vcs both`), `kleya-spaced` enforces four invariants on `repo/.git/`:

1. **Relative pointer paths.** `repo/.git/config` sets `worktree.useRelativePaths = true` (Git 2.48+). `ws/<ws>/.git` stores `gitdir: ../../repo/.git/worktrees/<ws>` and `repo/.git/worktrees/<ws>/gitdir` stores `../../../../ws/<ws>/.git` (with `commondir` set to `../..`) so mounts at `/Users/<op>/space/<name>` and `/home/ec2-user/space/<name>` resolve identically. If an older Git client writes an absolute host prefix matching the local mount root, `kleya-spaced` rewrites it to the matching relative form before snapshotting.
2. **Lease-bound worktree index.** `repo/.git/worktrees/<ws>/` (`index`, `HEAD`, `logs/`, `commondir`) routes to `LeasedWorkspace(<ws>)`. `git status`, `git diff`, and `git add` run locally with zero network round trips.
3. **Disabled background garbage collection.** `repo/.git/config` enforces `gc.auto = 0` and `maintenance.auto = false`. Worker hosts never unlink loose objects or rewrite packfiles implicitly. Stored snapshots, packlets and claims are deleted only by `kleya space gc`, which holds `refs/git_lock.sealed` and keeps every object younger than `GC_RETENTION_SECONDS`, as specified in ["Snapshot commit and garbage collection"](03-sparse-storage-and-s3.md#snapshot-commit-and-garbage-collection).
4. **Local ref locks.** Git and `jj` lock and update refs on the local mount without waiting for the network, online or offline. Refs reach other hosts as [contributions](#contributions). `refs/git_lock.sealed` is held during garbage collection and repair, and while an old [claim](#coordination-in-shared) is replaced (`GIT_LOCK_TTL_SECONDS = 15`). It is acquired with `If-None-Match: "*"` and released with `If-Match`. The age of a lock is the store's current time minus the store's modification time for `refs/git_lock.sealed`. A lock younger than `GIT_LOCK_TTL_SECONDS` blocks other writers. An older one may be replaced with `If-Match` on its ETag. A lock that verifies under the stored-record rules, with `acquired_at` as its `record_time`, may also be replaced once its own `expires_at` has passed by the store's time, so a holder can release it early. Nothing inside the lock can extend its life or prevent its replacement, and a lock that cannot be decrypted or verified ages in the same way. A holder that renews its lock writes the object again.

---

## Unattended commit signing (`git` and `jj`)

When `SpaceConfig.commit_signing` is `true` (default), acquiring or attaching a writer lease (`ws attach`, `space attach --node`) mints an ephemeral per-(workspace, epoch) composite `mldsa65-ed25519` subkey in `kleya-spaced`'s `Zeroizing` RAM (`cert_id = blake3::hash(b"kleya-space-commit-key-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`), and publishes a signed `CommitSigningCert` to `commits/certs/<cert_mac>.sealed` (where `<cert_mac>` is hex `blake3::keyed_hash(&k_name, cert_id.as_bytes())`, attested either directly by the operator's root `HybridSigningPublicKey` or by the holder's writer `SpaceGrant`, with `expires_at` capped by `SpaceGrant.expires_at`).

- `repo/.git/kleya-space/allowed_signers` is a deterministic read-only (`NFS3ERR_ROFS` on direct POSIX writes or unlinks) virtual `Coord` file synthesized locally by `kleya-spaced` from the verified `CommitSigningCert` set in `commits/certs/*.sealed` (ordered by `cert_id`, formatting `<author_email> namespaces="git",valid-after="<UTC>",valid-before="<UTC>" ssh-ed25519 <pub>`), eliminating multi-writer file races and unauthenticated signer injection.
- `kleya space exec --ws <ws> <space> -- <program> [arg...]` configures `git` (`gpg.format = ssh`, `commit.gpgsign = true`, `user.signingkey = key::ssh-ed25519 <pub>`, `gpg.ssh.program` invoking `kleya space sign-commit`, `gpg.ssh.allowedSignersFile` pointing to `repo/.git/kleya-space/allowed_signers`) and `jj` (`signing.behavior = "own"`, `signing.backend = "ssh"`, `signing.key = "ssh-ed25519 <pub>"`, `signing.backends.ssh.program` invoking `kleya space sign-commit`, `signing.backends.ssh.allowed-signers` pointing to `repo/.git/kleya-space/allowed_signers`) through environment variables without writing private keys into the mount.
- Because `git` and `jj` pass the unsigned commit buffer `P` to `sign-commit` on stdin and compute the VCS `commit_id` only after embedding the returned `SSHSIG`, `kleya-spaced` keys attestations on `payload_blake3 = blake3::hash(P)`. On each `-Y sign` request over `caps/spaces/<space>.sock`, `kleya-spaced` checks that its workspace lease epoch is still unfenced and `now < cert.expires_at`, emits a standard OpenSSH `SSHSIG` (`namespace = "git"`) from the subkey's `Ed25519` half (`sshsig_blake3 = blake3::hash(sshsig_pem_bytes)`), and records a detached `CommitAttestation` signed by `CommitSigningCert.commit_public_key` (`HybridSignature` over the `commit-attestation` CBOR transcript binding `cert_id`, `vcs`, `payload_blake3`, and `sshsig_blake3`, with optional `commit_id`) under `commits/sigs/<payload_mac>.sealed` (`<payload_mac> = hex(blake3::keyed_hash(&k_name, payload_blake3.as_bytes()))`, queued in the local encrypted journal while offline and flushed with Slice 1 objects before ref updates). `kleya space sign-commit` also implements `-Y find-principals`, `-Y check-novalidate`, and `-Y verify` against `allowed_signers` so `git log --show-signature`, `git verify-commit`, and `jj log` verify signatures inside `kleya space exec`.
- Releasing a lease, unmounting, `SpaceGrant` expiry, or HTTP `412` epoch fencing immediately zeroizes the in-memory commit-signing private key. `kleya space verify-commit <space> <rev>` resolves `<rev>` via `kleya-spaced`, extracts its embedded `SSHSIG` and unsigned commit payload `P`, derives `payload_blake3` and `<payload_mac>`, fetches `commits/sigs/<payload_mac>.sealed` and `commits/certs/<cert_mac>.sealed`, and verifies (1) `CommitSigningCert`'s root or `SpaceGrant` `HybridSignature` chain back to `SpaceId`, (2) `CommitAttestation`'s `HybridSignature` under `commit_public_key`, with the certificate and the attestation each judged at its own storage time, and (3) the embedded `SSHSIG` over `P` under `commit_public_key`'s `Ed25519` half.
- For signing, `now` and the attestation's `created_at` are the store's time. While the store cannot be reached, they are the daemon's estimate of it; see ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records). The host's wall clock is not used.
- An attestation must reach the store before its certificate expires, with `RECORD_TIME_SKEW_SECONDS` of tolerance. A commit signed offline whose attestation cannot be stored by then is reported as not verified, also by the daemon that signed it, because nothing would distinguish it from one signed after expiry. Sign such commits again under the current lease.
- A commit whose certificate has a grant that a revocation ends verifies only if both the certificate and the attestation reached the store by `revoked_at`. Certificates under a grant that the member was given later are not affected. An attestation that arrives later is refused even if the commit was made before, because nothing distinguishes the two. In `allowed_signers`, `valid-before` is the earlier of the certificate's `expires_at` and that `revoked_at`. Plain `git verify-commit` compares it with the date in the commit, which the signer chooses, so only `kleya space verify-commit` enforces the revocation.

---

## Local scratch (Slice 4) and `/artifacts` (Slice 1)

`.spaceignore` at `ws/<ws>/.spaceignore` (seeded with built-in defaults `**/target/`, `**/node_modules/`, `**/.venv/`, `**/__pycache__/`, `**/.pytest_cache/`, `**/*.local`, `**/.env.local`) marks matching subtrees as Slice 4 (`LocalScratch`).

- Slice 4 paths exist inside the lease-holder's encrypted local NVMe upper extent store and remain invisible to snapshot hashing, S3 uploads, and remote read-only observers.
- By default Slice 4 directories stay in-place inside `kleya-spaced`'s encrypted loopback upper store so tools sensitive to symlink `realpath` resolution (such as Node.js `node_modules`) see canonical paths and all local scratch bytes remain encrypted at rest under `kleya-spaced`'s memory-only key.
- `kleya space scratch path <space>` prints the mounted Space's host-local `<mountpoint>/scratch` directory path, and `kleya space scratch clean <space>` removes temporary entries inside it without affecting replicated workspace slices.
- Build outputs and datasets are published at `artifacts/<key>`, by a rename or by `kleya space artifact publish`. They are inspected with `kleya space artifact list` and copied out with `kleya space artifact get`.

**Publishing an artifact.** A regular file in `artifacts/` is published once it is renamed into place there, by itself or with a directory that contains it. It is then complete, and its content cannot change: writing to it, a change of its attributes, another link to it, renaming it and removing it fail with `NFS3ERR_ROFS`. A new version replaces it as a whole when another file is renamed to its path. A file that a program writes directly to its final path is not published, because nobody can tell when it is complete. It stays writable until it is renamed. A file that leaves `artifacts/` can be written to again, unless another name of it is still in `artifacts/`. Two kinds of names never make a file an artifact and are not listed: those that begin with `.kleya-publish-`, and those that an NFS client gives to an open file that is deleted (`.nfs` with a number). The same holds for everything in a directory with such a name.

Before an NFS client replaces or removes a file that a program has open, it renames the file to a `.nfs` name, and removes that once the program has closed it. For a published file, `kleya-spaced` answers this rename with success but adds the `.nfs` name and keeps the key. The program can therefore read the earlier version to its end, a new version takes over the key in one step, and a crash in between loses neither. The `.nfs` name can be removed. If a program tries to delete an artifact that is open, its client reports success although the artifact stays.

`kleya space artifact publish` writes the file under a `.kleya-publish-` name in `artifacts/`, has it stored and checks its length. It refuses a source that is not a regular file, and one whose length or modification time changes while it is copied. Only then does it create the directories of the key and rename the file to it. After an error, a full disk, Ctrl-C or `SIGTERM` (both exit `130`), the key has what it had before and no other file is left. If the daemon does not answer, an interrupted command gives up after `ARTIFACT_INTERRUPT_SECONDS_MAX` (20 s) and says that a file can be left, but its process ends only when the kernel stops waiting for the mount. An unfinished file that is left, as after a crash, is removed by a later `publish` `ARTIFACT_STAGED_AGE_MAX_SECONDS` (one day) after its last write. While a `publish` runs it holds a lock on its file, so that this never takes the file of one that is slow, whatever the clock says. Of several commands that publish the same key at once, the last rename wins. A key is a relative path of at most `ARTIFACT_KEY_BYTES_MAX` (4,096 bytes) without empty, `.` and `..` names, and each name has at most `FILE_NAME_BYTES_MAX` (255) bytes. It must not name a directory, begin with `.ws/`, have one of the two kinds of names above, or lead out of `artifacts/` through a symbolic link, also one that is put in place while the command runs. Keys that differ in case or in their Unicode form are different.

---

## Assumptions and open questions

**Assumptions**

- An exclusive creation succeeds for a program only if the server has answered a `CREATE3`. An NFS client may refuse one by itself if its `LOOKUP3` finds the file. Measured on 2026-12-24 with five mounts of the Linux client: ten programs (`set -o noclobber` in bash, `open` with `O_CREAT|O_EXCL`, and Python's mode `x`) claimed the same name at once, three of them after listing the directory, and every name was released and claimed a second time. In 1,000 rounds each over MinIO, AWS S3 and Cloudflare R2, every round had exactly one winner. Losing took 29, 123 and 319 ms at the median, and 1.1 s at most. The Apple client is only tested with several mounts on one host.
- Contributions are followed often enough with `SHARED_POLL_SECONDS`. Measured on 2026-12-24 with a store in memory: an idle host that holds one workspace made 419 requests in an hour, in a Space with 20 other workspaces and without peers. That is about 306,000 in a month, and the look for claims adds about 88,000.
- How soon commits are visible elsewhere depends on the size of the repository, because Git reads it through the mount. Measured on 2026-12-24 with 100,000 files, 500,000 objects, ten agents that each committed every 6 seconds, 100 Mbit/s and no peers, all on one busy machine: half of the commits were visible on another host within 63 seconds and 99 % within 120. The goal is 75 seconds for 99 %, so this has to be measured again on hosts of their own. The receiving host downloaded 1.2 times the size of the new objects.
- Git 2.48 or newer and `jj` 0.39.0 or newer are installed on Kleya Nodes by the bootstrap template; the VFS relative-path normalizer covers older local Git installations on operator laptops.

**Decisions**

- *Headless `repo/` directory.* **Forbid a working-tree checkout in `repo/`.** Eliminates contention on a root `.git/index` and colocated `.git/HEAD` across machines.
- *Claims have their own records.* **One object for each claim instead of a change to a shared root.** Limited agents can then take part without being able to sign shared data, and claims do not contend for one object.
- *Claims coordinate; they do not protect.* **They keep cooperating agents from doing the same work twice.** An agent with bucket access can delete or overwrite a claim. An irreversible action needs its own safeguard.
- *Claims lapse with the grant.* **No separate expiry or heartbeat.** An agent whose Node is gone frees its tasks without an operator, at the latest when its grant ends.
- *Note a claim before it is sent.* **Undo what no program was told of.** A creation that has failed for its program could otherwise block the task until the grant ends. The cost is two transactions of the local store for each claim.
- *Hold the reply for the Git lock.* **Wait instead of returning `NFS3ERR_JUKEBOX`.** Clients repeat after 4 to 16 s, which is most of `CLAIM_TIMEOUT_SECONDS`.
- *In-place scratch default.* **Keep Slice 4 directories such as `node_modules/` and `target/` in-place inside the encrypted local upper store and expose `kleya space scratch <path|clean>` for mount-local scratch management.** Node's module resolver resolves symlinks by default and breaks peer-dependency lookup when `node_modules` points outside the project hierarchy, while in-place upper extents preserve memory-key encryption at rest.
- *Contributions travel in the workspace snapshot.* **No record type of their own.** The lease already gives them a single writer, authority, confirmation and protection from garbage collection.
- *Contribute every own object.* **Do not work out which ones the branches need.** That takes no Git command and cannot leave out an object that a program was just about to use. The cost is that objects which no branch needs any more are kept until `git gc` deletes them.
- *Check contributed objects.* **Download and verify them before Git can see them.** Git looks in packs before loose objects, so a writer could otherwise replace a file in the history of others. The cost is that contributions do not hydrate on demand.
- *Never move the branch of another workspace.* **Keep the contributed value beside it.** Moving it would make the next commit there undo the other host's work without a word.
- *Hooks and config stay on the host.* **Both can run commands.** Sharing them would let a writer run code on every other host.

**Open questions**

- Should `kleya space scratch` add an opt-in `link --unencrypted-host-scratch` helper symlinking individual build directories such as `target/` directly to `/var/tmp/kleya-space/` when compiler `mmap` workloads want to bypass loopback NFS?
