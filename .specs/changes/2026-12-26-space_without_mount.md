# Change: Use a Space on a host that cannot mount it

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to cli and testing

On a Linux host whose kernel or container allows no NFSv3 mount, `kleya-spaced` will put the repository and the leased workspace on the local disk as ordinary files, a **local copy**. It will look for changes there every few seconds and take them into the encrypted local store that a mount writes to. From there everything stays as it is: flush, encryption in the bucket, leases, epochs, quarantine, and the way in which commits reach other hosts. A copy cannot refuse a write and is not encrypted on the disk, and the spec says what takes the place of each guarantee. Hosts that can mount go on to use NFSv3.

---

## Motivation

A Space is reached through a loopback NFSv3 mount. Two compute backends that Kleya is about to support cannot make one, as live probes on 2026-12-26 showed. ECS Fargate refuses every mount: a task has no `CAP_SYS_ADMIN`, cannot create a user namespace and has no `/dev/fuse`. The kernel of Lambda MicroVMs has no NFSv3 client, and `mount.nfs` ends with `Protocol not supported` before a request reaches the server.

Coding agents need little of what a mount gives. An agent works in one Git worktree that its host leases, and what others have to see of it are commits and the state of its files. Both can be read from an ordinary directory. The owner has decided for this form: copy the workspace to the local disk.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/08-local-copy.md` | The whole mechanism |
| [`spaces/specs/00-overview.md`](../spaces/specs/00-overview.md) | Goals 6 and 10, scope summary, a Decision |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Limits, `LocalCopyRecord`, `LocalCopyStatus` |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | What a copy shows; `kleya space claim` |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | The grant of a host with a copy |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Link to the new page; the missing Decision on NFSv3 and NFSv4 |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `--copy`, `claim`, what the commands do on a copy |
| [`spaces/README.md`](../spaces/README.md) | Index the new page |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |
| [`02-cli-surface.md`](../02-cli-surface.md) and [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `claim` in the lists of Space commands |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | `--space` on a Node that cannot mount |
| [`07-error-model.md`](../07-error-model.md) | Exit code when a mount is impossible |
| [`08-testing.md`](../08-testing.md) | Coverage of copies |

User documentation in the same delivery: [`docs/spaces.md`](../../docs/spaces.md) (a section "On a host that cannot mount"), [`docs/nodes.md`](../../docs/nodes.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its evals. [`AGENTS.md`](../../AGENTS.md) lists the new page.

---

## Proposed changes

Links in the quoted text resolve from the page that it goes to.

### `.specs/spaces/specs/08-local-copy.md` → new page (Add)

> # 08 — Local Copy on Hosts without a Mount
>
> **Status:** Draft · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Scope:** spaces
>
> **Read first:** [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md), [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md#flush) and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).
>
> A Linux host that cannot mount NFSv3 holds a Space as a **local copy**: ordinary files on its disk. `kleya-spaced` keeps the copy and its encrypted local store in step. The store has the same content and the same rules as under a mount, so flushes, leases, contributions, quarantine and recovery work from it without a change. Only the way between programs and the store is another one.
>
> ```text
>   mount:  program ── kernel ── NFSv3 server ──┐
>                                               ├── local store ── flush ── bucket, peers
>   copy:   program ── files ◀── pass ─────────▶┘
> ```
>
> ---
>
> ## Responsibilities
>
> 1. Find out whether the host can mount, before a grant is signed.
> 2. Write the repository and the leased workspaces to the disk, completely or not at all.
> 3. Bring what programs change into the local store within seconds, and say when it is stored.
> 4. Bring new commits and shared files of other hosts to the disk without overwriting what a program has done.
> 5. Stop using a workspace that another host has taken, with all edits that can still be read.
> 6. Delete the files at the end, except those that are not in the store.
>
> ---
>
> ## When a copy is used
>
> The daemon tries once in its life whether this host can mount. It runs its [mount command](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) with `retry=0` for a loopback port on which nothing listens, for at most `COPY_PROBE_TIMEOUT_SECONDS`. A host that can mount gets as far as the connection:
>
> | Result of the command | Host | `mount_support` |
> |---|---|---|
> | `Connection refused` | Can mount | `yes` |
> | `Protocol not supported` | The kernel has no NFSv3 client, as on a Lambda MicroVM | `impossible` |
> | `Operation not permitted` or `permission denied` from `mount.nfs` | No `CAP_SYS_ADMIN`, as on Fargate and in most containers | `impossible` |
> | `sudo` refuses because of the "no new privileges" flag | The daemon is not root and can never become it | `impossible` |
> | Anything else: `mount.nfs` or `sudo` missing, a password wanted, no answer in time | Someone can repair it | `failed`, with the message |
>
> `EnrollInfo` carries the result with its reason. macOS answers `yes` without a trial.
>
> | Command | Can mount | Impossible | Failed |
> |---|---|---|---|
> | `kleya space attach --node`, `kleya launch --space`, `kleya node harness --space` | Mount | Copy, and say so | Error as before |
> | The first with `--copy` | Copy | Copy | Copy |
> | `kleya space mount` on the operator's own machine | Mount | Exit `2`, naming `--copy` | Error as before |
> | The same with `--copy --ws <ws>` | Copy | Copy | Copy |
>
> A failed mount never turns into a copy by itself, because a copy gives up encryption on the disk. On a Node it is used only where nothing else is possible. `--copy` exists for tests, and for containers in which a mount is possible but not wanted. It is not a way to make builds faster, and macOS refuses it.
>
> A Space has one form at a time on a host. To change it, unmount and attach again. The local store is the same for both, so a store that was kept can be resumed in either form.
>
> ---
>
> ## What is on the disk
>
> The copy has the paths of a mount, by default at `~/space/<name>`:
>
> | Path | In a copy |
> |---|---|
> | `ws/<ws>/` | Every file of each leased workspace. Writable |
> | `repo/.git/` | The whole repository: objects, refs, `HEAD`, `config`, `info/exclude`, `kleya-space/allowed_signers` and `worktrees/<ws>/` of the leased workspaces |
> | `repo/.jj/`, `ws/<ws>/.jj/` | Not there, see [`jj`](#jj) |
> | `shared/` | A read-only view of what the hosts share. `shared/claims/` is not there |
> | `artifacts/` | Not there. `kleya space artifact list`, `get` and `publish` work |
> | `ws/.quarantine/` | Only what this copy has lost to another host since it began |
> | `.kleya/` | Unfinished and ended trees, and `copy.json` ([`LocalCopyRecord`](canonical-types.schema.json)) |
>
> The root has mode `0700`, so no other user but root can read anything. The root, `ws/`, `repo/`, and everything in `shared/` cannot be written to (`0555`, `0444`). Git therefore cannot add a worktree that nobody would store, and a program that writes to `shared/` gets `EACCES`. Root is not stopped by modes, so agents should not run as root. `status` names files that have appeared where nothing is stored.
>
> The directory must be empty, or be the copy of this Space. It must be on a file system that keeps files on a disk: `tmpfs` and network file systems are refused with `Validation`, because the daemon could then miss changes ([Changes without a new time](#changes-without-a-new-time)).
>
> ---
>
> ## Copying in
>
> **Whole, not on demand.** Without a file system of its own the daemon does not learn that a program opens a file. So everything is copied before a program starts: first `repo/`, then the workspace. The listings give the size in advance. If the volume would then have less than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation) left, or if there were more than `COPY_FILES_MAX` files, the attach fails with `Validation` and both numbers, and nothing is written. A partial or shallow clone would make the repository smaller, but [such a repository cannot be shared](02-namespace-and-vcs.md#contributions). A repository that is too large needs a Node with a larger disk or one that can mount.
>
> **Steps.**
>
> 1. Take the lease, as for a mount.
> 2. Write to `.kleya/new/`, up to `COPY_FETCHES_MAX` chunks at a time, in the order in which packlets hold them, so that [neighbours share a request](03-sparse-storage-and-s3.md#hydration-and-locality-prefetch-flow). Each chunk is checked as always. It is not kept in the chunk cache, because nothing reads it a second time.
> 3. Set modes and modification times from the snapshot. Links are created as they are and never followed.
> 4. Note in the local store the state of every file as it is on the disk, and rename the trees into place. `ws/<ws>/` appears last.
>
> `AttachGrant` answers once the lease is held. `kleya` then follows `Status`, shows files and bytes on stderr, and ends when the workspace is there. `kleya space exec` waits for that too.
>
> **After a failure or a stop.** A bucket that does not answer is tried again until the grant ends. Any other failure, such as a full disk, removes `.kleya/new/`, gives the lease back as a [failed attach](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) does, and appears in `status`. What a killed daemon leaves in `.kleya/new/` is deleted by the next one. No program ever sees part of a workspace, and the bucket is unchanged.
>
> Git finds other inode numbers and change times than its index has, so the first `git status` reads every file once. The files keep their modification times, so build tools that compare them work.
>
> ---
>
> ## Copying back
>
> ### Passes
>
> A **pass** compares the disk with the local store and takes over what is different. The next one begins `COPY_PASS_GAP_MIN_SECONDS` after the last has ended, or after `COPY_PASS_GAP_FACTOR` times its length if that is longer, but at most `COPY_PASS_GAP_MAX_SECONDS`. Passes also run when a command or a lease needs one.
>
> The daemon does not watch the directory. A pass looks at every file, so there is no event that can be lost, no limit on watches, and no other way of working after a restart. Listing 100,000 files with their attributes takes 0.12 s, and the names of 460,000 Git objects 0.06 s.
>
> A file is read if its inode number, size, mode, modification time or **change time** is another one than the store has noted. Programs can set the modification time and not the change time, so a file that is replaced with its old time is noticed. A pass does not enter directories that [`.spaceignore`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) names, such as `target/` and `node_modules/`. They stay on this disk, are never stored and end with it. `.gitignore` plays no part. Other build directories belong in `.spaceignore`, or they are uploaded.
>
> ### From the disk to the store
>
> What a pass finds goes into the store as if a client of the mount had changed it: under the same checks, with the same edit marks and names, and with the state of the file on the disk in the same transaction. A crash therefore never leaves a file that counts as stored although its content is not.
>
> The order makes every state in between a safe one:
>
> 1. Read `HEAD`, the refs and the files of `worktrees/<ws>/`, among them the index, and keep them in memory. Loose refs are read before `packed-refs`, as Git does.
> 2. Store new files in `repo/.git/objects/`. Git writes objects before what names them, so every object that the values of step 1 need is there by now. `git gc` can move objects from loose files or old packs into a new pack meanwhile. The pass therefore lists loose objects before packs, and lists the packs again until two listings agree and every file listed could be read.
> 3. Store new and changed files of the workspace.
> 4. Store what step 1 has read.
> 5. Remove what is gone from the disk. A renamed file is a new and a gone one, so it is there twice for a moment and never missing.
>
> No flush [begins to read the store](03-sparse-storage-and-s3.md#flush) during a pass. A flush that has begun does not hold up a pass, and neither do heartbeats.
>
> **Files that change while they are read.** The daemon looks at a file before and after it has read it, and reads again if it is another one, up to `COPY_READ_ATTEMPTS_MAX` times. Then the store keeps its last version and the next pass tries again. A file that has not kept still for `COPY_UNSTEADY_SECONDS`, such as a log, is stored as it was read. It can then mix two moments, which a flush of a mount never does. A file is not read again before ten times the length of its last reading has passed, unless a command waits for it. For several files that belong together, such as a database and its log, the rule for mounts holds: only programs that survive a power failure can rely on them.
>
> **What cannot be stored.** Sockets, pipes, devices, names that are not UTF-8, files over `FILE_BYTES_MAX`, files that the daemon's user cannot read, and other file systems mounted in the workspace are left out and named in `status`. Of hard links, each name becomes a file of its own.
>
> ### Changes without a new time
>
> A program that writes through a shared memory mapping changes the time of a file only when it first touches a page. Later writes to the page change nothing that `stat` shows, until the kernel has written the page to the disk. A daemon that relied on times alone would miss them for good.
>
> So a file that was read is **unsettled**. At most every `COPY_SETTLE_SECONDS`, and before each result that a command or a lease relies on, the daemon has the kernel write the file system back (`syncfs`), and reads the unsettled files once more. Only then are they settled. A write after this moment changes the time again. The same step catches two writes within one tick of the clock.
>
> ### Git
>
> Refs go both ways, so they are compared by value and not by file. The store keeps the values on which it and the disk agreed last:
>
> | Changed since then | Result |
> |---|---|
> | On the disk | Goes into the store, as a change made by a program |
> | In the store, by the daemon | Is written to the disk by `git update-ref --stdin` with the old value as a condition |
> | Both, in `refs/remotes/space/` or `refs/remotes/space-shared/` | The value of the daemon, which owns these refs |
> | Both, any other ref | The value on the disk. It is a change of this host, so the shared branch does not move, and the shared value is shown at [`refs/remotes/space-shared/`](02-namespace-and-vcs.md#shared-slices) |
>
> - **What others contribute** comes to the disk in the same order as on a mount: first the checked objects, then the refs. Before the daemon runs a Git command, which reads the disk, it writes the objects that the store has gained.
> - **No branch moves under a checkout.** While it changes branches, the daemon holds `HEAD.lock` of each worktree, which `git switch` needs as well. If Git has a lock, the change waits for the next pass.
> - **Config.** The daemon changes `repo/.git/config` under `config.lock` and only if the file is the one that it has read last. The [managed settings](02-namespace-and-vcs.md#git-git-worktree-mechanics) are the same.
> - **Removed objects**, for example after `git gc`, leave the store only when two passes in a row have not found them. Whatever replaces them is stored by then.
> - Hooks, reflogs of branches, `info/` and the rest that is [host-local](02-namespace-and-vcs.md#directory-layout-and-slice-routing) is not read. A stash is a ref, so `status` names it under `local_only`.
>
> Commits are signed as on a mount, because `kleya space sign-commit` talks to the daemon and not to the disk.
>
> ### `jj`
>
> A copy is for Git. `repo/.jj/` and `ws/<ws>/.jj/` stay in the store as they are and are not written to the disk. A workspace that has a Git worktree beside its `.jj/`, as `jj workspace add --colocate` makes it, can be used with Git alone. The next host with a mount goes on with `jj`, whose first command takes over the commits and files that Git has made. A workspace without a Git worktree is refused with `Validation`, which says so. `status` says that `jj` is not available.
>
> ---
>
> ## What `ws flush` promises
>
> `kleya space ws flush` runs a pass that begins after the command, with the write-back and the second reading of unsettled files, and then flushes. If it exits `0`, **everything that programs had written before the command was started is in the bucket and confirmed**, except ignored files and what `status` lists as left out. That includes commits and the index.
>
> It fails with exit `74` and names the files if one could not be read or did not keep still, and if the pass takes longer than `COPY_FLUSH_PASS_TIMEOUT_SECONDS`. All other files are flushed all the same. A program that still runs can write after the pass, so whoever needs a state that fits together stops the program first.
>
> ## How much can be lost
>
> A MicroVM or task that ends without a word takes its disk with it. Then everything is lost that no confirmed flush has:
>
> | Part | Time |
> |---|---|
> | Until a pass has seen the change | About 2 s, up to 30 s if a pass takes 3 s or more, and the length of the pass |
> | Until the flush begins | At most 10 s after the last flush in a workspace that comes to rest, up to 30 s in one that never does, and more on a slow connection, [as on a mount](03-sparse-storage-and-s3.md#flush) |
> | The flush itself | Usually a few seconds. A large new file takes as long as its upload |
>
> A copy adds the first row to what a mount loses. Commits are no exception. The dead host goes on to hold the lease, and the next one needs `--takeover`.
>
> - **A stop signal.** After `SIGTERM` the daemon runs the last pass, for at most `COPY_LAST_PASS_TIMEOUT_SECONDS`, then flushes and releases, as in [every teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry). Its limit of 90 s fits into the 120 s that Fargate gives at most. Programs should have ended before, so whoever supervises the units stops `kleya-spaced` after `kleya-noded`.
> - **The end of a MicroVM** after 8 hours is known in advance, and the daemon needs no signal for it: it flushes all the time. `kleya terminate` before that moment loses nothing.
>
> ---
>
> ## What a mount enforces and a copy does not
>
> | On a mount | On a copy | What a program sees |
> |---|---|---|
> | A workspace that another host has taken is read-only at once | It is moved away, see [below](#when-another-host-takes-the-workspace) | `kleya space exec` stops it with exit `75`. Any other program finds that `ws/<ws>` does not exist any more |
> | A `strict` workspace is read-only while its lease cannot be checked | Nothing stops a write. `exec` stops its program. No pass runs until the lease is checked, then the edits are taken over, or go to quarantine | `exec`: exit `75`. Others: nothing |
> | Workspaces of other hosts are read-only | They are not there | `ENOENT` |
> | `shared/` is read-only without an unlimited grant | The files are, for everybody but root. A changed one is replaced by the stored version with the next look | `EACCES` |
> | A new name in `shared/`, or a claim, succeeds on one host only | Not available through files. [`kleya space claim`](02-namespace-and-vcs.md#coordination-in-shared) takes a claim | `EACCES` or `ENOENT`, never a success that means nothing |
> | An artifact is published by a rename and then cannot change | `kleya space artifact publish` | `ENOENT` for `artifacts/` |
> | When the grant ends, no content can be read | The daemon takes over the last edits and [deletes the files](#the-end). A program that runs can read them until then | `ENOENT` |
> | Only the owner's user can read, and root cannot | Only the owner's user and root | |
> | Setuid and setgid bits are dropped, owners cannot be changed | Dropped when a file is stored; the disk keeps them | |
> | A file system error appears in the program that wrote | `status` and `ws flush` report it | Nothing |
> | Locks (`flock`, `fcntl`) work among programs of the host | The same, by the local file system | |
>
> A grant for a copy is always limited to workspaces. `--shared-write` is refused: with it, a mistake about a file that is missing on the disk would delete it for every host, and merging Nodes [can mount](02-namespace-and-vcs.md#merging-nodes).
>
> ### When another host takes the workspace
>
> The fence cannot reach into programs, so it takes the directory away from them:
>
> 1. `ws-lease` answers `fenced`, and `kleya space exec` begins to stop its program.
> 2. Rename `ws/<ws>/` to `ws/.quarantine/<ws>@epoch-<E>/`. New opens by the old path fail from now on. Programs that are in the directory or have files open go on there.
> 3. Run a pass over the renamed tree, with the write-back. This takes the place of the kernel's [write-back](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters).
> 4. Make the workspace read-only in the store and go on as on a mount: upload, store the `QuarantineRecord`, and give the workspace up.
>
> If step 3 fails, the edits stay in the directory and the next heartbeat goes on there. What a program writes after step 3 is only in the quarantine directory of this host, and `status` says so. A workspace without edits goes to `.kleya/ended/` and is deleted. The tree of the new holder is not shown. Attaching the workspace again copies it in anew.
>
> `kleya space quarantine list` and `delete` work. `restore` into a workspace that is a copy is refused with exit `2`: it would have to put files in the place of those that a program may be writing. It runs on a host with a mount.
>
> ---
>
> ## Plaintext on the disk
>
> Under a mount, the disk has only ciphertext, and its key exists only in memory. **A copy is plaintext:** the files of the workspace, the whole history in `repo/`, and `shared/`. Whoever can read the disk can read them: root, a backup or image of the disk, and the provider of the machine. If the platform encrypts the disk, then with its own keys. A daemon that is killed leaves the files there, and a grant that ends or is revoked removes them only if the daemon runs. Deleting frees the blocks and does not overwrite them. The bucket, the network and the local store are encrypted as before, and synced credentials stay in memory.
>
> The operator is told at each attach, on stderr:
>
> ```text
> node 'dev' cannot mount a Space (Protocol not supported)
> space 'work': copied to /home/ec2-user/space/work, 2.1 GiB in 48,210 files
> files there are not encrypted; root and whoever has the disk can read them until the Space is unmounted
> ```
>
> ### The end
>
> `kleya space unmount`, `ws release`, the end of a grant and a stop signal end a copy, or one workspace of it:
>
> 1. Run a pass. If it fails, a plain `unmount` or `ws release` fails with exit `74`, and nothing has changed.
> 2. Move the trees to `.kleya/ended/` and run a pass over them, for writes that came in between.
> 3. Flush and release, or keep the [local store](05-loopback-nfs-and-recovery.md#retained-local-store), as for a mount. If a plain command fails here, the trees go back to their places.
> 4. Delete each file that is as the store has noted it, then `shared/` and `repo/`, and `copy.json` last. Ignored directories are deleted too.
>
> With `--offline`, or when a grant ends, the edits are then in the encrypted store and the plaintext is gone. If the last pass could not take over a file, or a program has changed one since, it stays with its path in `.kleya/ended/`. The command says so and exits `74`, and `status` names it. `--discard` deletes everything. The quarantine directories go as well, because the store and the bucket have them.
>
> ---
>
> ## Restarts
>
> A daemon that has crashed leaves the files and its store. Programs go on, and nothing is brought back until the Space is attached again. As the grant is only in memory, the operator has to do that, as with a mount. The daemon then removes the Git locks that it had noted, runs a pass first, and [resumes the store](05-loopback-nfs-and-recovery.md#retained-local-store). Edits made without a daemon are therefore edits like any other. If another host has taken the workspace meanwhile, they go to quarantine.
>
> Files with a `copy.json` but without a store are what somebody has left who deleted the store by hand. Nothing says which of them are stored, so the attach fails with `Validation` and names the directory. `unmount --discard` deletes it.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The probe tells the hosts apart. Measured on 2026-12-26 with `nfs-utils` of Amazon Linux 2023: a kernel that can mount answers `Connection refused` after 1.2 s. Without `CAP_SYS_ADMIN`, and in a user namespace of its own, the answer is `Operation not permitted`. For NFS version 2, which this kernel lacks, it is `Protocol not supported`, the message that a MicroVM gives for version 3.
> - A write-back makes later writes through a mapping visible in the change time. Measured on XFS: of 20 files that were written again after they had been read, none showed it without a write-back and all 20 did after one. On `tmpfs`, all 20 stayed unnoticed in both cases.
> - The times for listings were measured on one machine with 16 processors, with everything in memory. A small task is slower, and the gap between passes follows from that.
> - `jj` 0.48 goes on in a colocated workspace in which Git alone has committed and edited meanwhile: it moved to the new `HEAD` and showed the edit.
> - The clock of the host does not matter. Times are compared only for equality.
>
> **Decisions**
>
> - *Another way into the same store.* **The files are a second front of the local store.** Everything that is hard about Spaces stays in one place and has its tests. Uploading straight from the disk would save the detour, but needs a second flush, fence and recovery.
> - *Look, do not watch.* **Compare the whole tree every few seconds.** `inotify` has a limit on watches that a container cannot raise, drops events when its queue is full, says nothing about mapped writes, and misses files in directories that are created quickly. A full comparison is needed to repair all of that, and is cheap enough to be the only way.
> - *Everything is copied.* **No files on demand and no partial clones.** An agent reads most of a source tree within its first commands, and Git itself needs a complete repository to be shared.
> - *Refs through Git.* **Change them with `git update-ref` and Git's own locks.** On a mount the daemon and Git meet in one store with transactions. On a disk only Git's protocol keeps them apart.
> - *Take the directory away.* **Rename a lost workspace instead of making it read-only.** Modes do not stop files that are open, and changing them on 100,000 files takes time in which programs go on. A path that is gone cannot be mistaken for a workspace that is held.
> - *Claims as a command.* **No exclusive creation in a directory.** A file that is created on the local disk looks like a claim and is none.
> - *Never delete what is not stored.* **Leave the file and fail.** A copy exists because of what programs write there, so the end is where a silent loss would hurt most.
> - *Git only.* **`jj` waits.** Operation heads would have to be merged in both directions while `jj` runs. Agents with Git worktrees do not need that.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/00-overview.md` → Goals (Modify)

Current text:

> 6. Encrypt all remote S3 payloads, identifying S3 key tokens, local `redb` metadata values, local chunk caches, and local workspace upper extents at rest using `ChaCha20-Poly1305` and `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) backed by local operator stores, with zero internal `SHA-256` or cloud KMS dependencies.

Becomes:

> 6. Encrypt all remote S3 payloads, identifying S3 key tokens, local `redb` metadata values, local chunk caches, and local workspace upper extents at rest using `ChaCha20-Poly1305` and `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) backed by local operator stores, with zero internal `SHA-256` or cloud KMS dependencies. The one exception is a [local copy](08-local-copy.md#plaintext-on-the-disk), whose files are plaintext on the disk of its host.

Current text:

> 10. Restrict each mount to the operating-system user running `kleya-spaced`, including on hosts shared with other users.

Becomes:

> 10. Restrict each mount to the operating-system user running `kleya-spaced`, including on hosts shared with other users. A [local copy](08-local-copy.md) is open to root as well.

### `.specs/spaces/specs/00-overview.md` → Scope summary (Modify)

Current text:

> | OS mount | Loopback `NFSv3` + `MOUNTv3` over `127.0.0.1` (Linux) or a Unix socket (macOS) | Owner-only access, zero FUSE, zero kexts, `unsafe_code = "forbid"` across workspace |

Becomes:

> | OS mount | Loopback `NFSv3` + `MOUNTv3` over `127.0.0.1` (Linux) or a Unix socket (macOS) | Owner-only access, zero FUSE, zero kexts, `unsafe_code = "forbid"` across workspace |
> | Hosts without a mount | [Local copy](08-local-copy.md) of the repository and the leased workspaces (Linux) | For Fargate, Lambda MicroVMs and containers; plaintext on the disk, Git only, limited grants only |

### `.specs/spaces/specs/00-overview.md` → Decisions (Add)

> - *Copy where nothing can be mounted.* **Ordinary files on the local disk, kept in step by `kleya-spaced`.** It works in every container and keeps the encryption of the bucket. FUSE, or an NFSv4 server, would work on Lambda MicroVMs, but not on Fargate, and each is a second file server to write and maintain. S3 Files encrypts on the server's side only, so AWS could read the content, and it knows neither leases nor epochs. Moving commits alone would lose the edits between them, and intercepting the system calls of programs fails with static ones.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `COPY_PROBE_TIMEOUT_SECONDS` | `5` | Trial whether the host can mount |
> | `COPY_FILES_MAX` | `1_000_000` | Names in a local copy, Git objects included |
> | `COPY_FETCHES_MAX` | `64` | Chunks fetched at the same time while copying in |
> | `COPY_PASS_GAP_MIN_SECONDS` | `2` | Shortest time between two passes |
> | `COPY_PASS_GAP_FACTOR` | `10` | That time as a multiple of the last pass, and between two readings of one file |
> | `COPY_PASS_GAP_MAX_SECONDS` | `30` | Longest time between two passes |
> | `COPY_SETTLE_SECONDS` | `60` | Shortest time between two write-backs in the background |
> | `COPY_READ_ATTEMPTS_MAX` | `3` | Readings of a file that changes, in one pass |
> | `COPY_UNSTEADY_SECONDS` | `60` | Time after which a file that never keeps still is stored as it was read |
> | `COPY_FLUSH_PASS_TIMEOUT_SECONDS` | `600` | Pass of `ws flush`, `ws release` and a plain `unmount` |
> | `COPY_LAST_PASS_TIMEOUT_SECONDS` | `45` | Last passes after a stop signal, at the end of a grant and with `--force` |
> | `COPY_LEFT_OUT_NAMES_MAX` | `64` | Names of left-out files in `Status`, which also has their number |
>
> Compile-time assertions keep `COPY_PASS_GAP_MIN_SECONDS` below `COPY_PASS_GAP_MAX_SECONDS`, that at or below `FLUSH_DELAY_MAX_SECONDS`, `COPY_PROBE_TIMEOUT_SECONDS` below `IPC_TIMEOUT`, and `COPY_LAST_PASS_TIMEOUT_SECONDS` at or below half of `SPACE_STOP_TIMEOUT_SECONDS`.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`LocalCopyRecord`** — plaintext `0600` file `.kleya/copy.json` in a [local copy](08-local-copy.md), holding `version` (`1`) and `space_id`. It is written before the first file of the Space and removed after the last one.
> - **`LocalCopyStatus`** — what `Status` says of a local copy: its `path`, its `state` (`copying`, `ready`, `failing`, `ending`), files and bytes, the end and length of the last pass, the number and names of files that are left out, and the last error.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Add)

After the paragraph "`repo/.git` is an empty bare repository":

> **Without a mount.** A host that cannot mount has `repo/.git/`, its leased workspaces and a read-only `shared/` as ordinary files. What differs from a mount is in [`08-local-copy.md`](08-local-copy.md).

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Coordination in `shared/` (Add)

At the end of the list under **Claims**:

> - **By command.** `kleya space claim take <space> <claim> [--text <text>]`, `release <space> <claim>` and `list <space>` do the same through the daemon. They follow the rules above for creation, removal and listing, and work on a mount and on a [local copy](08-local-copy.md), where they are the only way. `--text` is the content, at most `CLAIM_BYTES_MAX`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → What a grant for a Node allows (Add)

> **Local copies.** `kleya` reads `mount_support` from `EnrollInfo` before it signs. For a host that gets a [local copy](08-local-copy.md), it signs only grants that are limited to workspaces, also with `kleya space mount --copy` on the owner's own machine. `--shared-write` is refused there with `ConfigInvalid` (2), and nothing is signed. The daemon refuses an unlimited grant for a copy as well.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → introduction (Modify)

Current text:

> It serves the slices and recovery rules from [`01-domain-model.md`](01-domain-model.md) and [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md) to the user running `kleya-spaced` and to no other user.

Becomes:

> It serves the slices and recovery rules from [`01-domain-model.md`](01-domain-model.md) and [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md) to the user running `kleya-spaced` and to no other user. On a Linux host that cannot mount, a [local copy](08-local-copy.md) takes the place of the mount. The sections on teardown, the retained store, heartbeats and quarantine hold there too, with the differences named on that page.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Decisions (Add)

> - *NFSv3, not NFSv4.* **Serve the older protocol on every host that can mount.** An NFSv3 server keeps no state for its clients: a request carries a handle and an offset. NFSv4 makes the server keep client IDs, leases, open files and locks, and restore them after a restart. NFSv4.1 also requires sessions ([RFC 8881](https://www.rfc-editor.org/rfc/rfc8881.html), sections 2.10, 8 and 9). Kernel-local locks, with which `flock` and `fcntl` cost no request and need no code here, exist only for versions 2 and 3: Linux lists `nolock` and `local_lock` under them in `nfs(5)`, and macOS says the same of `locallocks` in `mount_nfs(8)`. What NFSv4 offers in return, such as compound requests, delegations and one port, helps on a network with latency and through firewalls. This mount has one client on the same host. The cost is that a kernel without an NFSv3 client, such as that of Lambda MicroVMs, cannot mount a Space.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--lease-mode strict|optimistic] [--site <label>]
> ```

Becomes:

> ```text
> kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--copy] [--lease-mode strict|optimistic]
>                   [--site <label>]
> ```

Current text:

> ```text
>                    [--mountpoint <path>] [--lease-mode strict|optimistic]
> ```

Becomes:

> ```text
>                    [--mountpoint <path>] [--copy] [--lease-mode strict|optimistic]
> ```

After the lines of `quarantine`, add:

> ```text
> kleya space claim take <name> <claim> [--text <text>]
> kleya space claim release <name> <claim>
> kleya space claim list <name> [--json]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Local copies (Add)

A new section after "Single quarantines":

> ## Local copies
>
> What a [local copy](08-local-copy.md) changes for each command:
>
> | Command | On a copy |
> |---|---|
> | `mount --copy` | Needs `--ws`, and signs a grant for that workspace only. Defaults to `strict`, because no sleeping laptop uses it |
> | `attach --node`, `launch --space`, `node harness --space` | Use a copy by themselves if the Node reports that a mount is impossible. `--mountpoint` names the directory. They end when the files are there, and show the progress on stderr |
> | `status` | A line `copy path=<path> state=<state> files=<n> bytes=<n> last_pass=<time> pass_ms=<n> left_out=<names> last_error=<error>`. `--json` has it as `copy`. `mounted` is false |
> | `ws attach` | Copies one more workspace in |
> | `ws flush` | Runs a pass and flushes, with [this promise](08-local-copy.md#what-ws-flush-promises) |
> | `ws release` | Runs a pass, flushes, releases, and deletes the files of the workspace |
> | `ws list`, `verify-commit`, `sign-commit`, `creds` | The same |
> | `exec` | Starts in the workspace on the disk and is watched in the same way. It waits while the files are still copied. If the copy has failed, it starts nothing and exits `74` with the reason |
> | `artifact publish`, `get`, `list` | The same results. The daemon reads or writes the file that `kleya` names |
> | `quarantine restore` | Exit `2` |
> | `scratch` | Exit `2`. The host has its own temporary directories |
> | `unmount` | [Ends the copy](08-local-copy.md#the-end) and deletes its files |
> | `gc`, `recover`, `members`, `revoke`, `rotate-keys` | Do not use a mount |
>
> **`claim`** exits `0` if the claim was taken or released. `take` exits `1` if somebody else holds it, and prints the workspace and the time on stderr. Both exit `74` if the store has not decided within `CLAIM_TIMEOUT_SECONDS`; the claim is then [undone](02-namespace-and-vcs.md#coordination-in-shared). `release` of a claim that this host may not release exits `2`.
>
> Wherever a command asks whether a Space is mounted on a Node, such as `kleya terminate` or `kleya node harness --space`, a copy that is `ready` counts too.

### `.specs/02-cli-surface.md` → Commands (Modify)

Current text:

> ```text
> kleya space <init|mount|unmount|status|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

Becomes:

> ```text
> kleya space <init|mount|unmount|status|ws|attach|quarantine|claim|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

The list in "`kleya node` and `kleya space`" gets `claim` at the same place, and `kleya space claim list --json` joins the commands that emit `CliEnvelope` list items.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

Becomes:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|quarantine\|claim\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted or copied) |

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Add)

> **A Node that cannot mount** gets the Space as a [local copy](../../spaces/specs/08-local-copy.md) at the same path. `kleya` learns this from the Node before it signs the grant, prints it on stderr, and waits until the files are there before it starts a shell, harness or job. If `--shared-write` was given, the Space is not attached and the command exits `2`. A Node that was just launched stays, and the message says so.

### `.specs/07-error-model.md` → mapping to exit codes (Modify)

Current text:

> A Space mount or unmount command that fails, times out or finds the mountpoint busy returns `Io` (74).

Becomes:

> A Space mount or unmount command that fails, times out or finds the mountpoint busy returns `Io` (74). `kleya space mount` on a host that can never mount returns `ConfigInvalid` (2) and names `--copy`. A [local copy](spaces/specs/08-local-copy.md) from which a file could not be stored, or whose last files were kept at its end, returns `Io` (74) with their names.

### `.specs/08-testing.md` → coverage list (Add)

> - Verify local copies of a Space on an ordinary Linux host: the probe with each answer; an attach that fails, is stopped or is killed at every step leaves neither a visible part nor a held lease; every kind of change reaches the bucket, also one that keeps size and modification time or goes through a mapping; with the daemon killed at each step of a pass, no snapshot has a ref without its objects or lacks a renamed file; Git and the daemon change the same refs at once and no commit is lost; a takeover, a pause, the end of a grant and `SIGTERM` keep every edit made before them; nothing is deleted that is not in the store. The same tests run in a container without `CAP_SYS_ADMIN`.

---

## Type changes

`spaces/specs/canonical-types.schema.json`. The answer `enroll-info` gets `mount_support`, and a daemon that does not send it can mount. The request `attach-grant` gets `copy` (default `false`), and the answer `status` gets `copy`. `SpaceIpcRequest` and `SpaceIpcResponse` get the variants below. An artifact path names a file of the user that runs both programs.

```json
{
  "$comment": "Folds into the spaces canonical-types.schema.json. New: MountSupport, LocalCopyRecord, LocalCopyStatus, ClaimEntry and the request and response variants. Changed: enroll-info gains mount_support (MountSupport), attach-grant gains copy (boolean), status gains copy (LocalCopyStatus or null).",
  "$defs": {
    "MountSupport": {
      "type": "object",
      "additionalProperties": false,
      "required": ["result"],
      "properties": {
        "result": { "enum": ["yes", "impossible", "failed"] },
        "reason": { "type": "string", "maxLength": 1024 }
      }
    },
    "LocalCopyRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" }
      }
    },
    "LocalCopyStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["path", "state", "files", "bytes", "files_total", "bytes_total", "left_out_count", "left_out"],
      "properties": {
        "path": { "type": "string", "pattern": "^/", "maxLength": 4096 },
        "state": { "enum": ["copying", "ready", "failing", "ending"] },
        "files": { "type": "integer", "minimum": 0, "maximum": 1000000 },
        "bytes": { "type": "integer", "minimum": 0 },
        "files_total": { "type": "integer", "minimum": 0, "maximum": 1000000 },
        "bytes_total": { "type": "integer", "minimum": 0 },
        "last_pass_at": { "type": ["integer", "null"], "minimum": 0 },
        "last_pass_ms": { "type": ["integer", "null"], "minimum": 0 },
        "left_out_count": { "type": "integer", "minimum": 0 },
        "left_out": { "type": "array", "maxItems": 64, "items": { "type": "string", "maxLength": 4096 } },
        "last_error": { "type": ["string", "null"], "maxLength": 1024 }
      }
    },
    "ClaimEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "workspace", "claimed_at", "is_own"],
      "properties": {
        "name": { "$ref": "#/$defs/ClaimName" },
        "workspace": { "oneOf": [{ "$ref": "#/$defs/WorkspaceName" }, { "type": "null" }] },
        "claimed_at": { "type": "integer", "minimum": 0 },
        "is_own": { "type": "boolean" }
      }
    },
    "CopyIpcRequest": {
      "$comment": "Variants to add to SpaceIpcRequest.oneOf.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "claim"],
          "properties": {
            "ipc_version": { "const": 1 },
            "kind": { "const": "take-claim" },
            "claim": { "$ref": "#/$defs/ClaimName" },
            "text": { "type": "string" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "claim"],
          "properties": {
            "ipc_version": { "const": 1 },
            "kind": { "const": "release-claim" },
            "claim": { "$ref": "#/$defs/ClaimName" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "const": 1 },
            "kind": { "const": "list-claims" },
            "after": { "$ref": "#/$defs/ClaimName" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "from", "key"],
          "properties": {
            "ipc_version": { "const": 1 },
            "kind": { "const": "publish-artifact" },
            "from": { "type": "string", "pattern": "^/", "maxLength": 4096 },
            "key": { "$ref": "#/$defs/ArtifactKey" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "key", "to"],
          "properties": {
            "ipc_version": { "const": 1 },
            "kind": { "const": "fetch-artifact" },
            "key": { "$ref": "#/$defs/ArtifactKey" },
            "to": { "type": "string", "pattern": "^/", "maxLength": 4096 }
          }
        }
      ]
    },
    "CopyIpcResponse": {
      "$comment": "Variants to add to SpaceIpcResponse.oneOf. The other new requests answer ok or error.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "held_by"],
          "properties": {
            "kind": { "const": "claim-held" },
            "held_by": { "$ref": "#/$defs/ClaimEntry" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "claims", "more"],
          "properties": {
            "kind": { "const": "claims" },
            "claims": { "type": "array", "items": { "$ref": "#/$defs/ClaimEntry" } },
            "more": { "type": "boolean" }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

### What is reused, and where new code goes

No crate and no dependency edge is added. `kleya-cli` learns only the new IPC types from `space-core`.

| Crate | Reused | New |
|---|---|---|
| `space-core` | Everything | Pure decisions: `local_copy.rs` compares a listing with noted states, orders a pass, applies the table for refs, and reads the result of the probe. The limits |
| `space-nfs` | `EncryptedLocalStore`, `SpaceVfs`, extents, edit marks, capture and quarantine. Not used in a copy: `server.rs`, `rpc.rs`, `peer.rs`, `mount.rs` | `vfs/taken_over.rs`: changes read from a disk, in batches, with the checks and marks of the calls for clients. A field `on_disk` in `StoredInode` for the noted state |
| `space-daemon` | Attach, flush, heartbeats, takeover, contributions, publication, teardown | `local_copy/` with `place.rs` (store to disk), `pass.rs` (disk to store) and `refs.rs` |

- **The seam exists.** `OsMounts` in [`os_mount.rs`](../../crates/space-daemon/src/os_mount.rs) has `prepare`, `mount`, `write_back`, `unmount` and `force_unmount`. Flush, release, fence, pause, narrower grants and teardown all call `write_back` first (`try_write_back` in [`teardown.rs`](../../crates/space-daemon/src/service/teardown.rs)). For a copy that is a pass. `AttachedSpace.nfs` becomes an enum of a mount and a copy, and `mounted_at()` answers for both, because Git commands of the daemon need the path. `UNMOUNT_LIMIT` applies to mounts only.
- **Changes like those of a client.** `SharedChange` in [`contributed.rs`](../../crates/space-nfs/src/vfs/contributed.rs) shows how to change many names in one transaction. It sets no edit marks and asks no `LeaseGate`, and the new code has to do both.
- **Git commands.** `RepoTools` in [`tools.rs`](../../crates/space-daemon/src/contributions/tools.rs) works on a path. `MountUse::begin` is the place to bring new objects to the disk first. `install_pack` in [`apply.rs`](../../crates/space-daemon/src/contributions/apply.rs) lets Git write a pack through the mount and then marks it in the store, so on a copy the pack has to be taken over in between.
- **File access.** Walk with `openat` and `O_NOFOLLOW`, do not leave the device, and set modes on the descriptor so that the `umask` has no effect. `nix` is there with the feature `fs`.
- **Signals.** The unit order on Nodes without systemd belongs to the [AWS backends](#other-change-specs).

### Pull requests

Each can be tested on an ordinary Linux host without AWS. The store is `space-core::fakes` or MinIO, and the daemons are real ones on loopback. Until C7 a copy needs `--copy`, which is hidden in the help.

| PR | Content | After | Tests |
|---|---|---|---|
| C1 | Probe, `mount_support`, `status`, exit `2` of `mount` | — | A mount of version 2 stands for a kernel without a client; `setpriv` without `CAP_SYS_ADMIN`; no new privileges; `sudo` or `mount.nfs` missing; no answer at 5 s |
| C2 | Decisions in `space-core` | — | Tables and generated histories: each attribute changed alone; every pair of ref changes; gap at 0, 200 ms, 3 s and beyond |
| C3 | Taking over in `space-nfs` | — | Same store content as after the same calls over NFS; refused while fenced, paused or not leased; power failure after each transaction; full volume |
| C4 | Workspace files both ways, `--copy`, `ws flush`, the plain end | C1–C3 | [Below](#boundary-and-failure-tests) |
| C5 | Repository both ways | C4 | Two hosts, one with a mount and one with a copy: commits, index, unfinished rebase and a contributed pack cross in both directions; Git and the daemon race for a ref 1,000 times |
| C6 | Fence, pause, narrower grant, expiry, `SIGTERM`, crash and resume | C5 | A crash point after each step; edits made while no daemon ran; a program that goes on writing |
| C7 | `attach`, `launch` and `harness` choose the form, `exec` waits, `shared/`, artifact commands, documentation and skill | C6 | `unified_cli` against loopback daemons; the whole path in a container without `CAP_SYS_ADMIN` |
| C8 | `kleya space claim` | — | 10 programs on a mount and a copy take one name; an unknown result; also on macOS |

C1, C2, C3 and C8 can start at once. Live runs on Fargate and a MicroVM belong to the pull requests of the AWS backends.

### Boundary and failure tests

- `COPY_FILES_MAX` and the free space: one below, equal, one above. A volume that fills up during the copy, on a small loop device.
- A file that is written with its old size and modification time; replaced by a rename; changed through a mapping after it was read; changed in the same tick; changed on every reading; growing without end.
- `COPY_READ_ATTEMPTS_MAX` and `COPY_UNSTEADY_SECONDS` one below, equal and one above, with a paused clock.
- File to directory and back, file to link, a link that leads out of the workspace, names that differ in case, empty directories, mode `0000`, a socket, a pipe, a name that is not UTF-8, a mounted file system in the workspace.
- A branch switch that replaces 10,000 files, with the daemon killed at random, and `git gc` and `git repack -ad` in a loop beside running passes: every snapshot in the bucket opens, and its refs have their objects (`git fsck --connectivity-only`).
- `target/` with 100,000 files is neither listed nor stored, and costs no pass more than its own entry.
- The end with a program that still writes: nothing that is not in the store is deleted.
- A marker value in a workspace file is found nowhere in the state directory and the logs, and nowhere on the disk after a clean end except in free blocks.
- Measured and printed, not asserted: the length of a pass over 100,000 files and 460,000 objects with 1 and 4 processors, copying in at 50 ms per request and 100 Mbit/s, and the time from `git commit` to the ref on another host.

### Other change specs

They are on branches of their own and are not linked, because the files are not on this one.

| Change spec | Overlap |
|---|---|
| `aws_compute_backends` | Says that Spaces work on EC2 only, and has `spaces: false` for `fargate` and `microvm`, a refusal of `--space` with exit `2`, a Decision against copies and pull request B9. With this change, `NodeBackend.spaces` becomes `mount`, `copy` or `none`. The supervisor gets `kleya-spaced` as a unit for each Space, which starts after and stops after `kleya-noded`, and `SUPERVISE_STOP_SECONDS` (90) has to leave the daemon its own 90 s below the 120 s of ECS. The task or execution role needs the policies for the Space's bucket. The unit runs as the development user, which must have no way to become root on a MicroVM |
| `node_agents` | Brings the default mountpoint, `--no-mount`, and `exec` that starts in the workspace. `exec-env` returns `mountpoint`, which for a copy is its path. `--no-mount` and `--copy` exclude each other. Merge it before C7 |
| `space_repository` | `import` and `ws attach --branch` run Git in the mount. On a copy `import` needs an unlimited grant and is refused. `--branch` works with `git worktree add` into the empty `ws/<ws>/`, and leaves out `jj` |
| `space_command_output` | Changes the output of `attach` and `status`, which get a line for the copy |
| `spaces_cache` | Adds `07-build-cache.md`, hence the number 08 here. Its directories and endpoint do not use the mount and work beside a copy. Its reason for copying into `node_modules/`, another file system, does not hold there: hard links are possible |
| `node_library` | None in the design. It refuses a Library inside a mounted Space, and has to treat a copy the same way |

---

## Merge plan

1. Create `.specs/spaces/specs/08-local-copy.md` from its block. Index it in [`spaces/README.md`](../spaces/README.md) and in [`AGENTS.md`](../../AGENTS.md).
2. Apply each other block to its page, and set that page's `**Date:**` to the merge date. Each pull request may apply the blocks that it implements.
3. Fold the `$defs` into [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json). `CopyIpcRequest` and `CopyIpcResponse` are not kept as types: their variants go into `SpaceIpcRequest` and `SpaceIpcResponse`.
4. If `aws_compute_backends` is merged first, change its rows and its Decision on Spaces as [above](#other-change-specs).
5. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD`. Move it to `.specs/changes/merged/` and add one `../` to each relative link.
6. Move its entry in [`.specs/README.md`](../README.md) from Proposed to Merged.

The Decision on NFSv3 and NFSv4 describes what exists and can be merged at once.

---

## Assumptions and open questions

**Assumptions**

- Fargate and MicroVMs behave as probed on 2026-12-26 with platform 1.4.0 and base image `al2023-1` version 4. The probe of the daemon itself has not run on either.
- `syncfs` on the overlay file system of a container writes back the files of its upper layer, as it does on XFS. Pull request C7 checks this in a container.
- The bucket and `kleyad` can be reached from both. A MicroVM on the managed connector has no UDP, so its peers go through a relay.

**Decisions**

- *One form for both backends.* **Copies on Fargate and on MicroVMs.** A file server for MicroVMs would keep the guarantees of a mount there, and Fargate would need the copy all the same.
- *Not for speed.* **Other hosts can use `--copy`, and this change does nothing to make it attractive there.** Checkouts and builds on a slow mount are worth their own work, which should not cost encryption and fencing.
- *Limited grants only.* **`--shared-write` is refused.** Every rule for merging shared data relies on the daemon seeing changes in one store with transactions. The Nodes that need full access are few and can mount.
- *Claims come along.* **Three commands in this change.** Without them agents on these hosts could not take part in what the others coordinate, and the code behind them exists.

**Open questions**

- *May a Node use a copy without being asked?* The operator has chosen a backend that cannot mount, but may not know that files are then plaintext. **Recommendation:** yes, on Nodes, and only where a mount is impossible, with the lines on stderr. An extra flag would be part of every such command and soon mean nothing. If the owner wants to rule copies out, a field `local_copy: never` in `SpaceConfig` can follow.
- *Should the owner's `kleya space mount` fall back to a copy as well?* **Recommendation:** no. On an own machine an impossible mount is a surprise, and exit `2` with the name of the option is the better answer.
- *Is `jj` needed on these Nodes?* **Recommendation:** leave it out until somebody uses `jj` there. It would be one more pull request after C6, for operations and their heads.
- *Should `quarantine restore` work into a copy?* **Recommendation:** not now. A host with a mount can do it, after the workspace was released.
- *How long may an attach take before `kleya launch --space` gives up?* Copying a large repository takes minutes. **Recommendation:** no limit as long as bytes arrive, and an interrupt that leaves the daemon copying.
