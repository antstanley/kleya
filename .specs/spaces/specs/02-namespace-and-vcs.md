# 02 — Logical Namespace and Version Control Semantics

**Status:** Draft · **Date:** 2026-12-24 · **Owner:** Ant Stanley · **Scope:** spaces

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
│   │   ├── refs/                      # Slice 2: Coord (git_lock.sealed on .lock)
│   │   ├── packed-refs                # Slice 2: Coord (git_lock.sealed on .lock)
│   │   ├── config                     # Slice 2: Coord (managed VCS guardrails)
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
└── shared/                            # Slice 2: Coord (blackboard)
    └── claims/                        # One ClaimRecord for each file (task claims)
```

Direct working-tree file creation at `repo/` outside `.git/` and `.jj/` returns `NFS3ERR_ACCES`. All checkouts reside under `ws/<ws>/`.

**What is published.** `kleya-spaced` publishes `ws/<ws>/` except `LocalScratch` paths. Each file in `shared/claims/` is a stored record that every host sees, as described [below](#coordination-in-shared). Files written under `repo/` (including `repo/.git/worktrees/<ws>/`), `artifacts/` and the rest of `shared/` stay on the host that wrote them. What this page and the [outage matrix](05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix) say about replicating these areas takes effect only once something publishes them. The first client write to one of these areas marks it **unpublished** in the local store, which is then [retained](05-loopback-nfs-and-recovery.md#retained-local-store) when the Space is unmounted. `kleya space status`, `unmount` and `kleya terminate` name the unpublished areas, and `ws release` warns if `repo/` is one. Git commits reach other hosts by pushing to a Git remote.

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
- New commits, trees, blobs, and operation records written under `repo/.jj/repo/store/`, `repo/.git/objects/`, `repo/.jj/repo/op_store/`, and `repo/.jj/repo/index/` replicate asynchronously as immutable Slice 1 objects.
- Directory mutations in `repo/.jj/repo/op_heads/heads/` map to an Observed-Remove Set backed by AEAD-sealed `refs/op_heads/<op_mac>.sealed` objects in S3 (where `<op_mac>` is hex `blake3::keyed_hash(&k_name, op_id.as_bytes())` and the decrypted payload is a writer-signed `OpHeadRecord`) plus `AnnounceOpHeads` frames over `kleya/space/1`. Concurrent `jj` commands in different regions leave multiple head IDs present, which `jj` merges automatically on the next invocation using its operation DAG (`View::wc_commit_ids` keys working-copy commits by `WorkspaceId`).

---

## Git (`git worktree`) mechanics

When Git worktrees are enabled on a Space (`--vcs git` or `--vcs both`), `kleya-spaced` enforces four invariants on `repo/.git/`:

1. **Relative pointer paths.** `repo/.git/config` sets `worktree.useRelativePaths = true` (Git 2.48+). `ws/<ws>/.git` stores `gitdir: ../../repo/.git/worktrees/<ws>` and `repo/.git/worktrees/<ws>/gitdir` stores `../../../../ws/<ws>/.git` (with `commondir` set to `../..`) so mounts at `/Users/<op>/space/<name>` and `/home/ec2-user/space/<name>` resolve identically. If an older Git client writes an absolute host prefix matching the local mount root, `kleya-spaced` rewrites it to the matching relative form before snapshotting.
2. **Lease-bound worktree index.** `repo/.git/worktrees/<ws>/` (`index`, `HEAD`, `logs/`, `commondir`) routes to `LeasedWorkspace(<ws>)`. `git status`, `git diff`, and `git add` run locally with zero network round trips.
3. **Disabled background garbage collection.** `repo/.git/config` enforces `gc.auto = 0` and `maintenance.auto = false`. Worker hosts never unlink loose objects or rewrite packfiles implicitly. Stored snapshots, packlets and claims are deleted only by `kleya space gc`, which holds `refs/git_lock.sealed` and keeps every object younger than `GC_RETENTION_SECONDS`, as specified in ["Snapshot commit and garbage collection"](03-sparse-storage-and-s3.md#snapshot-commit-and-garbage-collection).
4. **Coordinated ref locks with offline journal fallback.** Creating a `.lock` file under `repo/.git/refs/` or `repo/.git/packed-refs.lock` while online acquires `refs/git_lock.sealed` via S3 `If-None-Match: "*"` (`GIT_LOCK_TTL_SECONDS = 15`), flushes referenced Slice 1 objects before committing the ref rename, and releases `refs/git_lock.sealed` with `If-Match`. While offline, ref transitions `(ref_name, old_oid, new_oid)` record in the encrypted local journal and replay via compare-and-swap on reconnect; if `ref_name` moved away from `old_oid` remotely, `kleya-spaced` preserves `new_oid` at `refs/heads/space-diverged/<branch>-<endpoint_short>` without overwriting the remote ref. The age of a lock is the store's current time minus the store's modification time for `refs/git_lock.sealed`. A lock younger than `GIT_LOCK_TTL_SECONDS` blocks other writers. An older one may be replaced with `If-Match` on its ETag. A lock that verifies under the stored-record rules, with `acquired_at` as its `record_time`, may also be replaced once its own `expires_at` has passed by the store's time, so a holder can release it early. Nothing inside the lock can extend its life or prevent its replacement, and a lock that cannot be decrypted or verified ages in the same way. A holder that renews its lock writes the object again.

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
- Git 2.48 or newer and `jj` are installed on Kleya Nodes by the bootstrap template; the VFS relative-path normalizer covers older local Git installations on operator laptops.

**Decisions**

- *Headless `repo/` directory.* **Forbid a working-tree checkout in `repo/`.** Eliminates contention on a root `.git/index` and colocated `.git/HEAD` across machines.
- *Claims have their own records.* **One object for each claim instead of a change to a shared root.** Limited agents can then take part without being able to sign shared data, and claims do not contend for one object.
- *Claims coordinate; they do not protect.* **They keep cooperating agents from doing the same work twice.** An agent with bucket access can delete or overwrite a claim. An irreversible action needs its own safeguard.
- *Claims lapse with the grant.* **No separate expiry or heartbeat.** An agent whose Node is gone frees its tasks without an operator, at the latest when its grant ends.
- *Note a claim before it is sent.* **Undo what no program was told of.** A creation that has failed for its program could otherwise block the task until the grant ends. The cost is two transactions of the local store for each claim.
- *Hold the reply for the Git lock.* **Wait instead of returning `NFS3ERR_JUKEBOX`.** Clients repeat after 4 to 16 s, which is most of `CLAIM_TIMEOUT_SECONDS`.
- *In-place scratch default.* **Keep Slice 4 directories such as `node_modules/` and `target/` in-place inside the encrypted local upper store and expose `kleya space scratch <path|clean>` for mount-local scratch management.** Node's module resolver resolves symlinks by default and breaks peer-dependency lookup when `node_modules` points outside the project hierarchy, while in-place upper extents preserve memory-key encryption at rest.

**Open questions**

- Should `kleya space scratch` add an opt-in `link --unencrypted-host-scratch` helper symlinking individual build directories such as `target/` directly to `/var/tmp/kleya-space/` when compiler `mmap` workloads want to bypass loopback NFS?
