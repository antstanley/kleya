# Change: Use a Space on a host that cannot mount it

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to cli and testing

On a Linux host whose kernel or container allows no NFSv3 mount, `kleya-spaced` will put the repository and the leased workspace on the local disk as ordinary files, a **local copy**. It will look for changes there every few seconds and take them into the encrypted local store that a mount writes to. From there everything stays as it is: flush, encryption in the bucket, leases, epochs, quarantine, and the way in which commits reach other hosts. Git and `jj` both work in a copy. A copy cannot refuse a write and is not encrypted on the disk, and the spec says what takes the place of each guarantee. Claims and `kleya space artifact publish` and `get` need a mount and do not work on a copy. Hosts that can mount go on to use NFSv3, and nothing changes for them.

---

## Motivation

A Space is reached through a loopback NFSv3 mount. Two compute backends that Kleya is about to support cannot make one, as live probes on 2026-12-26 showed. ECS Fargate refuses every mount: a task has no `CAP_SYS_ADMIN`, cannot create a user namespace and has no `/dev/fuse`. The kernel of Lambda MicroVMs has no NFSv3 client, and `mount.nfs` ends with `Protocol not supported` before a request reaches the server.

Coding agents need little of what a mount gives. An agent works in one Git worktree that its host leases, and what others have to see of it are commits and the state of its files. Both can be read from an ordinary directory. The owner has decided for this form: copy the workspace to the local disk.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/08-local-copy.md` | The whole mechanism |
| [`spaces/specs/00-overview.md`](../spaces/specs/00-overview.md) | Goals 6 and 10, scope summary, an Assumption, a Decision |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Limits, `MountSupport`, `LocalCopyRecord`, `LocalCopyStatus` |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Hosts without a mount; claims need a mount |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | The grant of a host with a copy |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Link to the new page; the missing Decision on NFSv3 and NFSv4 |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `--copy`, the default lease mode, what the commands do on a copy |
| [`spaces/README.md`](../spaces/README.md) | Index the new page |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | A copy needs `kleyad` as a mount does |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | `--space` on a Node that cannot mount |
| [`07-error-model.md`](../07-error-model.md) | Exit code when a mount is impossible |
| [`08-testing.md`](../08-testing.md) | Coverage of copies |

User documentation in the same delivery: [`docs/spaces.md`](../../docs/spaces.md) (a section "On a host that cannot mount"), [`docs/nodes.md`](../../docs/nodes.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its evals. [`AGENTS.md`](../../AGENTS.md) and [`spaces/README.md`](../spaces/README.md) list the new page.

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
> 4. Bring new commits and shared files of other hosts to the disk without touching what a program works on.
> 5. Stop using a workspace that another host has taken, with all edits that can still be read.
> 6. Delete the files at the end, except those that are not in the store.
>
> ---
>
> ## When a copy is used
>
> For `EnrollInfo` the daemon finds out whether this host can mount. The first line that applies decides:
>
> | Test | `mount_support` |
> |---|---|
> | The bounding set of the daemon (`CapBnd` in `/proc/self/status`) lacks `CAP_SYS_ADMIN`, as on Fargate and in most containers. No program that it starts can mount, `sudo` included | `impossible` |
> | The daemon is not root and has `NoNewPrivs: 1`, as a development user on a Lambda MicroVM. It can never become root | `impossible` |
> | A trial ends with `Connection refused`. The host got as far as the server | `yes` |
> | A trial ends with `Protocol not supported`. The kernel has no NFSv3 client, as on a Lambda MicroVM | `impossible` |
> | A trial ends with `Operation not permitted` or `permission denied` from `mount.nfs`, as in a user namespace | `impossible` |
> | Anything else: `mount.nfs` or `sudo` missing, a password wanted, no answer in time | `failed`, with the message |
>
> A **trial** is the [mount command](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) of the daemon with `retry=0` in the C locale, for a loopback port on which nothing listens, for at most `COPY_PROBE_TIMEOUT_SECONDS`. The first two lines need no trial, so an image without `nfs-utils` gets a copy too. `yes` and `impossible` are kept for the life of the daemon. After `failed`, the next `EnrollInfo` tries again. macOS answers `yes` without a trial. The keys in the answer are read after the trial, because a grant that ends meanwhile replaces them.
>
> | Command | Can mount | Impossible | Failed |
> |---|---|---|---|
> | `kleya space attach --node`, `kleya launch --space`, `kleya node harness --space` | Mount | Copy, and say so | Error as before |
> | The first with `--copy` | Copy | Copy | Copy |
> | `kleya space mount` on the operator's own machine | Mount | Exit `2`, naming `--copy` | Error as before |
> | The same with `--copy --ws <ws>` | Copy | Copy | Copy |
>
> A failed mount never turns into a copy by itself, because a copy gives up encryption on the disk. `--copy` exists for tests, and for containers in which a mount is possible but not wanted. macOS refuses it. The answer comes from the Node, which can lie. A false `impossible` gains it nothing: it gets a narrower grant for content that it may read anyway.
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
> | `ws/<ws>/` | Every file of each leased workspace, with its `.jj/`. Writable |
> | `repo/.git/` | The whole repository, with `worktrees/<ws>/` of the leased workspaces. Writable, as Git needs it |
> | `repo/.jj/` | The whole `jj` repository of the Space, if it has one. Writable, see [`jj`](#jj) |
> | `shared/` | A read-only view of what the hosts share. `shared/claims/` is not there |
> | `artifacts/` | Not there |
> | `ws/.quarantine/` | Only what this copy has lost to another host since it began |
> | `.kleya/` | Unfinished and ended trees, and `copy-id`, 16 random bytes as hex |
>
> The root has mode `0500`, so no other user but root can read anything. `ws/`, `repo/`, and everything in `shared/` have no write permission either (`0555`, `0444`). Git and `jj` therefore cannot add a worktree or workspace in `ws/` that nobody would store, and a program that writes to `shared/` gets `EACCES`. The daemon gives itself the permission for the moment of a change there. These modes stop mistakes. They do not stop root, or a program of the same user that changes them. `status` names files that have appeared where nothing is stored.
>
> **The record of the copy.** `<state_dir>/<space>/copy.json` ([`LocalCopyRecord`](canonical-types.schema.json)) has the path of the copy, its `copy-id`, and the `boot_id` of the kernel under which it was made. It is written before the first file and removed after the last one. It is not encrypted, so that a daemon without a key can say where files are and `unmount --discard` can delete them. It stays in `<state_dir>` also if [`store_dir`](05-loopback-nfs-and-recovery.md#place-of-the-local-store) has the local store elsewhere, so that it is found while that disk is not there. The daemon reads, changes and deletes files only in a directory whose `copy-id` is the one in the record.
>
> The directory must be empty or be the copy in the record. It must not be inside the local copy of any Space, whose passes would store its files for everybody who reads that Space. For the same reason it must neither contain the place of the local store nor lie in it, and no place of a store may be chosen in a copy. It must not be in `<state_dir>` either, also while the store is elsewhere: a move back to the usual place clears that place first. Links on the paths are resolved first. It must be on ext4, XFS, or an overlay file system that is not mounted `volatile`. Others are refused with `Validation`: on `tmpfs`, on network file systems and with `volatile`, the daemon could miss changes ([Changes without a new time](#changes-without-a-new-time)).
>
> ---
>
> ## Copying in
>
> **Whole, not on demand.** Without a file system of its own the daemon does not learn that a program opens a file. So everything is copied before a program starts: first `repo/`, then the workspace. The listings give the size in advance. If the volume would then have less than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation) left, or if there were more than `COPY_FILES_MAX` files, copying in fails with both numbers, and nothing is written. The limit on files applies only here. A partial or shallow clone would make the repository smaller, but [such a repository cannot be shared](02-namespace-and-vcs.md#contributions). A repository that is too large needs a Node with a larger disk or one that can mount.
>
> **Each tree has a state in the local store.** The trees are `repo/` and each `ws/<ws>/`. The state says where a tree is and what its files mean, also after a crash:
>
> | State | Meaning | After a crash |
> |---|---|---|
> | `new` | It is being written in `.kleya/new/` | It is deleted and written again, unless it is already at its path. Then the rename was the last step, and it becomes `placed` |
> | `placed` | It is at its path, and passes read it | The next pass goes on. If this host does not hold the workspace any more, it becomes `ended` |
> | `lost` | It is on its way to `ws/.quarantine/`, or there | Looked for at both paths, then [the takeover](#when-another-host-takes-the-workspace) goes on |
> | `ended` | Everything in it that could be stored is in the store. It is being deleted | The deletion goes on |
>
> **A missing tree is no deletion.** Passes take over deletions only from a tree that is `placed` or `lost`, and only while `copy-id` is right and the directory of the tree is there. Otherwise a pass fails and changes nothing. So neither an unfinished copy, a half-deleted one nor a lost disk can empty a workspace in the bucket.
>
> **Steps.**
>
> 1. Take the lease as for a mount, and load the tree into the local store. If the store was kept, its tree with its edits is the source and not the snapshot in the bucket.
> 2. Write the files to `.kleya/new/`, up to `COPY_FETCHES_MAX` chunks at a time, in the order in which packlets hold them, so that [neighbours share a request](03-sparse-storage-and-s3.md#hydration-and-locality-prefetch-flow). Each chunk is checked as always. It passes through the chunk cache, because only chunks that wait for the cache share a request, and the cache gives it up when the volume needs the space.
> 3. Set modes and modification times from the store. Links are created as they are. Every path is opened name by name below the root and no link is followed, also when files are read or deleted later.
> 4. Sync the files (`syncfs`), note in the local store the state of every file as it is on the disk, rename the tree to its path, and note it as `placed`.
> 5. Do steps 2 to 4 for `repo/` first. Then [take over](02-namespace-and-vcs.md#contributions) what the last holder contributed, which needs Git and so the repository on the disk. `ws/<ws>/` comes last.
>
> `AttachGrant` answers once the lease is held. `kleya` then follows `Status`, shows files and bytes on stderr, and ends when the workspace is there. An interrupt ends only the waiting, with exit `130`. `kleya space exec` waits for its workspace too.
>
> **The worktree comes with its workspace**, also for the first one: `repo/` is copied in without any `worktrees/<ws>/`, and each workspace brings its own just before `ws/<ws>/`. So copying in can stop after any step and go on with another workspace. If the worktree is there already from an earlier try, it stays if it is what the store has. If not, it is written again, unless it has something that the store lacks: then the workspace is refused with `Validation`, and the file is named.
>
> **Branches that come with a workspace** are taken over on the disk, by Git, after a pass. While no worktree is there, they move as on a mount. After that they are only created. One that exists on the disk with another value is treated as [changed by both](02-namespace-and-vcs.md#contributions), so no branch moves that a program uses. If the takeover fails, the workspace waits, `status` says why, and others are copied in meanwhile.
>
> **After a failure or a stop.** A bucket that does not answer is asked again every `COPY_FETCH_RETRY_MS` until the grant ends, and `status` says why the workspace is not there yet. Any other failure, such as a full disk, removes `.kleya/new/`, and a tree that was already renamed but could not be noted as `placed`, gives the lease back as a [failed attach](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) does, and appears in `status`, which names the workspace under `failed`. A workspace whose edits are in a store that was kept is not given back. What a killed daemon has left stays unread until the Space is attached again. No path of a workspace ever shows part of it, and the bucket is unchanged.
>
> Git finds other inode numbers and change times than its index has, so the first `git status` reads every file once. The files keep their modification times, so build tools that compare them work.
>
> ---
>
> ## Copying back
>
> ### Passes
>
> A **pass** compares the disk with the local store and takes over what is different. The next one begins `COPY_PASS_GAP_MIN_SECONDS` after the last has ended, or after `COPY_PASS_GAP_FACTOR` times its length if that is longer, but at most `COPY_PASS_GAP_MAX_SECONDS`. Passes also run when a command or a lease needs one. All these times are taken from the clock that nobody can set.
>
> The daemon does not watch the directory. A pass looks at every file, so there is no event that can be lost, no limit on watches, and no other way of working after a restart. Listing 100,000 files with their attributes takes 0.12 s, and the names of 460,000 Git objects 0.06 s.
>
> A file is read if its inode number, size, mode, modification time or **change time** is another one than the store has noted. Programs can set the modification time and not the change time, so a file that is replaced with its old time is noticed. A pass does not enter directories that [`.spaceignore`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) names, such as `target/` and `node_modules/`. They stay on this disk, are never stored and end with it. `.gitignore` plays no part. Other build directories belong in `.spaceignore`, or they are uploaded.
>
> ### From the disk to the store
>
> What a pass finds goes into the store as if a client of the mount had changed it: under the same checks, with the same edit marks and names, and with the state of the file on the disk in the same transaction. A crash therefore never leaves a file that counts as stored although its content is not. A file that is read again and has the same content is no edit, and only its noted state changes.
>
> The transaction is durable a moment later and not at once, as for a client that has not asked for `fsync`. A power failure can undo the latest ones, content and noted states together, and the next pass finds the changes again. So the store is synced before a file is deleted from the disk because the store has it.
>
> Each copying in of a tree gets a number, and the noted states carry it. So what an earlier copy has noted never counts for a new one, whose directory may be empty, and nothing has to be deleted for that.
>
> The repository on the disk can also name worktrees of workspaces that this host does not hold, for example after a takeover, and `kleya-space/`, which only the daemon writes. The store keeps its own version of both, `status` names the worktrees as `not-stored-here`, and the rest of the Git state is stored.
>
> The order makes every state in between a safe one:
>
> 1. Read the refs, `HEAD` and the files of `worktrees/<ws>/`, among them the index, and keep them in memory. Submodule repositories in `worktrees/<ws>/modules/` can be too large for that and are stored as other files in step 4, or in step 6 if step 5 has to store the directory of the worktree first. If `repo/.git/` or its `HEAD`, `objects/` or `refs/` is not there, the pass fails and changes nothing. `repo/` is read-only, so `rm -rf repo/.git` leaves an empty directory. Loose refs are read before `packed-refs`, as Git does.
> 2. Store new files in `repo/.git/objects/`. Git writes objects before what names them, so the objects that step 1 needs are there by now. `git gc` can move objects from loose files or old packs into a new pack meanwhile. The pass therefore lists loose objects before packs, and lists the packs again until two listings agree and every file listed could be read.
> 3. Read again what step 1 has read. If anything is different, begin again at step 1, up to `COPY_READ_ATTEMPTS_MAX` times. Objects that do not keep still in step 2 count as such an attempt too. So does an object that cannot be stored, because a ref could need it. After that the store keeps the Git state of the last pass, and the next pass tries again. A `HEAD` of one branch is therefore not stored with the index of another, and no ref without objects that were deleted meanwhile. A reflog can name an object that Git has made after step 2. The next pass stores it.
> 4. Store new and changed files of the workspaces, and the rest of `repo/.git/`.
> 5. Store what step 1 has read, in one transaction. It also removes the names that both readings lack. The directory of a worktree that has submodules in the store goes with them in step 8.
> 6. List the trees once more if one of these is true, and store what is new in that listing:
>    - a command or a lease waits for the pass,
>    - a name is gone, or was gone or stood for another file when it was to be read,
>    - a file has become a directory, or the reverse,
>    - a submodule waits for the directory of its worktree,
>    - a name stands for another file than the store has noted, and the noted one is nowhere in the listing, as after `mv a b; touch a`.
> 7. Read once more what step 1 has read, and compare.
> 8. Remove the names that both listings lack.
>
> **Renames.** A program can move a file from a directory that has not been listed yet to one that has. One listing then has it nowhere. The second one begins after the first has ended and finds the file at its new path, where it is stored before the old name goes. A file that is moved twice within the two listings can still be missed. The next pass stores it. If a file has become a directory, or the reverse, in both listings, the old and the new one are exchanged in one transaction, and what is below a new directory is stored after that.
>
> **Nothing goes while something waits.** The content of a name that is gone may be on the disk under another one, which the pass has seen and could not store. So names are removed or exchanged only if everything new of the pass is in the store, in every workspace and in the repository, because files move between them. Each step is therefore done for all trees before the next one. A file that is still the one that the store has under its name, such as a log that a program writes, is only out of date there and holds up nothing. `status` names it all the same. Four kinds of files wait for the next pass, and `status` names them as changing:
>
> - A listed file that changed on every reading, or was gone or replaced when it was read. One that the second listing has under some name is judged by that listing.
> - A file that has become a directory or the reverse, and what is below it, until both listings agree.
> - A submodule whose worktree could not be stored, because the Git state did not keep still.
> - A new file in the second listing whose name belonged to a file that the first listing still had and the second has not. That one may have been moved during the second listing, and the store has it only under this name.
>
> A file that can never be stored, such as one over `FILE_BYTES_MAX`, does not hold up the others. Only its own former name stays in the store, which the inode number tells. The same holds for a file that was moved to where nothing is stored, such as the index of `jj`. There its size and modification time have to be the same too, because the number of a deleted file soon belongs to a new one, and `jj` makes many. Without that the deleted file would stay in the store and come back on the next host. Git objects are the exception: a new pack has the content of all that `git repack` has deleted for it. If one of them cannot be stored, all objects stay in the store.
>
> Names that `.spaceignore` covers, and that the store has from a mount or from before the pattern was written, leave it only with the directory that led to them.
>
> **No flush reads half a pass.** No flush [begins to read the store](03-sparse-storage-and-s3.md#flush) during a pass, or after one that was cut short until another has ended. A flush that has begun does not hold up a pass, and neither do heartbeats.
>
> **Files that change while they are read.** The daemon looks at a file before and after it has read it, and reads again if it is another one, up to `COPY_READ_ATTEMPTS_MAX` times. Then the store keeps its last version and the next pass tries again. A file that has not kept still for `COPY_UNSTEADY_SECONDS`, such as a log, is stored as it was read, and `status` names it. It can then mix two moments, which a flush of a mount never does. A file is not read again before `COPY_PASS_GAP_FACTOR` times the length of its last reading has passed, unless a command waits for it or it belongs to the Git state, all of which would have to wait with it. For several files that belong together, such as a database and its log, the rule for mounts holds: only programs that survive a power failure can rely on them.
>
> **What cannot be stored.** Of hard links, each name becomes a file of its own. `status` names everything else that stays out, with the reason:
>
> | Found in a workspace | `ws flush` and a plain end |
> |---|---|
> | A socket, a pipe or a device. It has no content | Succeed and name it on stderr |
> | A name that is not UTF-8, a submodule whose name ends in `.lock`, a file over `FILE_BYTES_MAX`, a path with more than 128 names, which a mount refuses too, a file or directory that the daemon's user cannot read, another file system that is mounted there | Exit `74` and name it, because content would be lost |
>
> **A full disk.** The copy and the local store share a volume unless `store_dir` names another one, and programs do not see the store's reserve. If the store finds no room, it gives up cached chunks and the extents of flushed files [as under a mount](03-sparse-storage-and-s3.md#flushed-files-and-their-extents). If that is not enough, the pass ends, `status` shows the copy as `failing`, and the edits stay in their files until a later pass has room. Nothing is deleted from the store or the disk. An edit needs its size a second time until it is flushed, so a workspace should not fill more than half of what is free after copying in.
>
> ### Changes without a new time
>
> A program that writes through a shared memory mapping changes the time of a file only when it first touches a page. Later writes to the page change nothing that `stat` shows, until the kernel has written the page to the disk. A daemon that relied on times alone would miss them for good.
>
> So a file that was read is **unsettled**, and every pass that a command or a lease waits for reads it once more, whatever its times say. In the background, at most every `COPY_SETTLE_SECONDS`, the daemon settles files in this order:
>
> 1. Note the change time of each unsettled file.
> 2. Write a file in `.kleya/` until its change time differs from all of these.
> 3. Have the kernel write the file system back (`syncfs`).
> 4. Read the files. One that still has the change time of step 1 is settled.
>
> Each write to a settled file changes its time: the write-back has made its pages read-only, and the clock of the file system has moved on. The order matters. A page that is written after step 3 and before step 4 is open for further writes that nobody sees, but the file then has a new time and stays unsettled. Step 2 does the same for two writes within one tick of the clock. If Git state turns out to have changed without a new time, the next pass reads the whole Git state again.
>
> ### Git
>
> **The daemon never moves a branch that a program can have checked out.** It writes to the repository of the copy only new objects, `refs/remotes/space/`, `refs/remotes/space-shared/`, `kleya-space/allowed_signers`, and the branches that [come with a further workspace](#copying-in). Everything else in `repo/.git/` goes from the disk to the store.
>
> - **What others contribute** comes to the disk in the same order as on a mount: first the checked objects, then the refs. The refs are changed by `git update-ref --stdin`, in one transaction that deletes and one that writes. If Git has a lock, the change waits for the next look. Objects wait while a workspace is being copied in.
> - **Every branch counts as checked out.** If a shared branch moves, its value appears at [`refs/remotes/space-shared/<branch>`](02-namespace-and-vcs.md#shared-slices), and the local branch stays where it is, like one beside its `origin`. An agent merges it or rebases onto it. A new shared branch appears there only. Shared tags are not created.
> - **Refs are taken over by value.** The store gets the refs of the disk with those of the daemon. Changes that programs make to the daemon's refs, or to `allowed_signers`, are not taken over, and are undone when the daemon next compares them with the store, at least every `SHARED_POLL_SECONDS`. `git verify-commit` on such a host proves as little as the file it reads. `kleya space verify-commit` does not use it.
> - **Config** gets its [managed settings](02-namespace-and-vcs.md#git-git-worktree-mechanics) and the shared keys when it is copied in, if they arrive within `SHARED_FIRST_TIMEOUT`. After that only programs change it. Shared keys that others change come with the next copying in.
> - **Deleted objects**, for example after `git gc`, leave the store under the rule for two listings, and only if step 5 has stored the refs of the same pass and step 7 finds them unchanged. Otherwise a branch that is deleted after step 3 would stay in the store without the objects that `git gc` has removed with it.
> - **Host-local data** goes to the store too, as on a mount: hooks, reflogs, `config.worktree` and submodule repositories. So a stash, with all its older entries, keeps the local store at the end and is named under `local_only`. Lock files, unfinished files of Git and commit-graphs are not read. A submodule whose name ends in `.lock` cannot be told from a lock by its path. It is not stored, and `status` names it as `unsupported-name`.
>
> Commits are signed as on a mount, because `kleya space sign-commit` talks to the daemon and not to the disk.
>
> ### `jj`
>
> **`jj` works in a copy as in a mount**, in workspaces with a Git worktree beside their `.jj/` (`jj workspace add --colocate`) and in those without one. `repo/.jj/` and `ws/<ws>/.jj/` are on the disk, with the relative pointers that they have in the store. The passes take them over in the [same eight steps](#from-the-disk-to-the-store) as Git's files:
>
> | Files | Treated like |
> |---|---|
> | `op_store/` and the tables in `store/extra/`, which never change | Git objects. They are stored in step 2, and they go only by the rule for deleted objects |
> | `op_heads/heads/` and `store/extra/heads/` of the repository. `checkout`, `tree_state` and `type` in `ws/<ws>/.jj/working_copy/`, and `ws/<ws>/.jj/repo` | Refs, `HEAD` and the index. Steps 1, 3 and 7 read them, and step 5 stores them in one transaction with those of Git |
> | The `type` file of every store, and `store/git_target` | Git objects, because no command works without them |
> | `index/` and `workspace_store/`, except their `type`, `config-id`, the lock files `lock` and `*.lock`, and `.tmp*` | Lock files of Git. They stay on this disk and end with the copy. `jj` makes its index again |
>
> `jj` writes in the same order: objects, tables and operations first, and then the names that lead to them. It adds a new head before it removes the old one. So a stored head always has its operation, and that has its commits.
>
> **No pass reads while `jj` is in the middle of a command.** In a workspace with a Git worktree, `jj` first moves the `HEAD` of Git and then writes its operation. A state from between the two looks to the next `jj` as if Git had made the commit, and it makes a divergent change of it. So steps 1, 3 and 7 also try for a shared lock (`flock`, without waiting) on `repo/.jj/repo/git_import_export.lock` and on the `working_copy/working_copy.lock` of each leased workspace, and give it back at once. If `jj` has one of them, that counts as a state that did not keep still. For this the daemon neither makes nor removes such a file. `jj` removes the file after each command, so a lock counts only if the path still names the file that was locked. A file that nobody has locked, such as one that a killed `jj` has left, counts for nothing. `jj` holds no lock while an editor is open. A background pass leaves the state of Git and `jj` to the next pass after `COPY_READ_ATTEMPTS_MAX` attempts. A pass that a command waits for, and a last pass, try again every `COPY_JJ_LOCK_WAIT_MS` within their own time limit.
>
> **`jj` waits if it never keeps still.** If no state could be stored for `COPY_UNSTEADY_SECONDS`, or a last pass has used half of its time limit, the daemon takes the same locks before step 1 and keeps them until step 3 has ended, for at most `COPY_JJ_HOLD_SECONDS`. It makes the files if they are not there, and removes them before it lets go, as `jj` does. A `jj` that starts meanwhile waits and then goes on. Step 2 is short then, because the passes before have stored almost all objects. If this fails too, for example because Git changes refs all the time, the store keeps the state of the last pass that succeeded, and `status` names `repo/.git` as `changing`.
>
> **Modification times matter to `jj`**, which takes a file for unchanged if its size and time are those in `tree_state`. Copying in sets the times of the store, also that of `tree_state` itself, so `jj` reads no file again and misses no edit. `jj` needs no attribute that a copy does not keep, and no file watcher.
>
> **What arrives.** The daemon writes to `repo/.jj/` only while a workspace is [copied in](#copying-in), and it only adds. In this order it writes the Git objects, tables and operations, the heads of the tables, the refs, and the operation heads last. The [managed setting](02-namespace-and-vcs.md#jujutsu-jj-workspace-mechanics) of `jj` is made before all this. The refs include the tags and remote-tracking refs that [come with the workspace](02-namespace-and-vcs.md#contributions). A branch that has another value on the disk gets `space-diverged/<branch>-<endpoint_short>` for the new one. If a ref were missing when an operation arrives that names it, `jj` would delete the bookmark, and without the setting also hide its commits. The [trial](02-namespace-and-vcs.md#shared-slices) comes first, as on a mount, and has the same outcome if it fails.
>
> - **Two heads** are normal after that. The next `jj` command of any program merges them and says `Concurrent modification detected, resolving automatically.` The daemon does not merge, and it does not remove the head that another one contains, because `jj` does that itself. A program that runs `jj` meanwhile is not disturbed and needs no lock of the daemon.
> - **Shared operations of other hosts** do not arrive while the copy exists, because the daemon moves no branch here. In a workspace with a Git worktree, a shared branch that has moved is the bookmark `<branch>@space-shared` after the next `jj` command, and without one after `jj git import`. `jj rebase -d main@space-shared` is the usual next step. When the workspace goes to another host, `jj` merges the operations there.
> - **Contributions of others** are where a mount has them. `git branch <name> space/<ws>/<branch>` makes a branch of one, and with it a bookmark.
>
> **What is stored and what is lost.** The rules are those of Git. `ws flush` covers the operations, the working-copy commit and the bookmarks. Operations go to other hosts [with the workspace](02-namespace-and-vcs.md#contributions). After a crash of the daemon, passes go on with the files as they are. After a restart of the host, `repo/.jj/` is copied in anew from the store like the rest. A `jj` that was killed can leave a stale working copy, which `jj workspace update-stale` repairs without losing an edit, or an `index.lock` of Git, which the user deletes. Both are the same on a mount.
>
> **When another host takes the workspace**, `ws/<ws>/.jj/` moves to the quarantine with it. Its pointer leads nowhere from there, like the one of Git, so `jj` cannot be used in that directory. The pass over the tree stores the last working copy that `jj` has noted. The operations are in the repository, and the host goes on to contribute them with its next workspace. If a grant no longer names a workspace, or ends, the workspace ends as described [below](#the-end), with the same last passes.
>
> **Workspaces of `jj` outside of `ws/`** can be made with `jj workspace add` and work. Their commits and operations are stored with the repository. Their files are not stored, and they stop working when the copy ends. A complete repository that a program makes inside a workspace, with a directory instead of a file at `.jj/repo`, is a set of files like any others. It gets the managed setting too, because it can use the refs of the Space.
>
> Settings that `jj config set --repo` or `--workspace` makes, also the managed one, are in the home directory of the user and stay on the host.
>
> ---
>
> ## What `ws flush` promises
>
> `kleya space ws flush` runs a pass that begins after the command and reads every unsettled file again, and then flushes. If it exits `0`, **everything that programs had written to the workspace, its index and the repository before the command was started is in the bucket and confirmed**, with three exceptions:
>
> - ignored files,
> - what this host [does not contribute](02-namespace-and-vcs.md#contributions), such as tags and stashes, which `status` lists under `local_only`,
> - sockets, pipes and devices, which stderr names.
>
> "Written" means that the call of the program has returned. What a program still holds in its own buffers is not written.
>
> It exits `74` and names the reason if a file with content could not be stored or did not keep still, if the Git state did not keep still, if the disk is full, and if the pass takes longer than `COPY_FLUSH_PASS_TIMEOUT_SECONDS`. All other files are flushed all the same. If another host has taken the workspace, it exits `75` as on a mount. A program that still runs can write after the pass, so whoever needs a state that fits together stops the program first.
>
> ## How much can be lost
>
> A MicroVM or task that ends without a word takes its disk with it. Then everything is lost that no confirmed flush has:
>
> | Part | Time |
> |---|---|
> | Until a pass has seen the change | About 2 s, up to 30 s if a pass takes 3 s or more, and the length of the pass. For writes through a mapping, up to `COPY_SETTLE_SECONDS` more |
> | Until the flush begins | At most 10 s after the last flush in a workspace that comes to rest, up to 30 s in one that never does, and more on a slow connection, [as on a mount](03-sparse-storage-and-s3.md#flush) |
> | The flush itself | Usually a few seconds. A large new file takes as long as its upload |
>
> A copy adds the first row to what a mount loses. Commits are no exception. The dead host goes on to hold the lease, and the next one needs `--takeover`.
>
> - **A daemon that has crashed** stores nothing until the Space is attached again, and programs do not notice. On a mount they would stop. `kleya space exec` therefore says once on stderr that edits are not being stored if it cannot reach the daemon for `COPY_SILENCE_SECONDS`, and leaves the program running.
> - **A stop signal.** After `SIGTERM` the daemon runs the last pass, for at most `COPY_LAST_PASS_TIMEOUT_SECONDS`, then flushes and releases, as in [every teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry). Its limit of 90 s fits into the 120 s that Fargate gives at most. Programs should have ended before, so whoever supervises the units stops `kleya-spaced` after `kleya-noded`.
> - **The end of a MicroVM** comes at the latest after 8 hours and is known in advance. `kleya terminate` before that moment ends the copy in order.
>
> ---
>
> ## What a mount enforces and a copy does not
>
> | On a mount | On a copy | What a program sees |
> |---|---|---|
> | A workspace that another host has taken is read-only at once | It is moved away, see [below](#when-another-host-takes-the-workspace) | `kleya space exec` stops it with exit `75`. Any other program finds that `ws/<ws>` does not exist any more |
> | A `strict` workspace is read-only while its lease cannot be checked | Nothing stops a write. `exec` stops its program. Passes go on into the local store, and no flush runs until the lease is checked. If it was taken, the edits go to quarantine | `exec`: exit `75`. Others: nothing |
> | Workspaces of other hosts are read-only | They are not there | `ENOENT` |
> | `shared/` is read-only without an unlimited grant | The files are. A changed one is not taken over and is replaced by the stored version with the next pass | `EACCES` |
> | A claim in `shared/claims/` succeeds on one host only | Claims cannot be made or seen | `ENOENT` or `EACCES`, never a success that means nothing |
> | An artifact is published by a rename and then cannot change | Artifacts can only be [listed](06-ipc-and-daemon.md#local-copies) | `ENOENT` for `artifacts/` |
> | `allowed_signers` cannot be changed | A program can change it for a moment | See [Git](#git) |
> | When the grant ends, no content can be read | The daemon takes over the last edits and [deletes the files](#the-end). A program that runs can read them until then | `ENOENT` |
> | Only the owner's user can read, and root cannot | Only the owner's user and root | |
> | Setuid and setgid bits are dropped, owners cannot be changed | Dropped when a file is stored; the disk keeps them | |
> | Ignored files stay in a store that is kept, encrypted | They are deleted at every end, with files such as `.env.local` | |
> | A full disk or another error appears in the program that wrote | `status` and `ws flush` report it | Nothing |
> | Locks (`flock`, `fcntl`) work among programs of the host | The same, by the local file system | |
>
> A grant for a copy is always limited to workspaces. `--shared-write` is refused: with it, a mistake about a file that is missing on the disk would delete it for every host, and merging Nodes [can mount](02-namespace-and-vcs.md#merging-nodes).
>
> ### When another host takes the workspace
>
> The fence cannot reach into programs, so it takes the directory away from them:
>
> 1. `ws-lease` answers `fenced`, and `kleya space exec` begins to stop its program.
> 2. Note the tree as `lost`, and rename `ws/<ws>/` to `ws/.quarantine/<ws>@epoch-<E>/`. New opens by the old path fail from now on. Programs that are in the directory or have files open go on there. The Git link in it leads nowhere any more, so they cannot commit from it.
> 3. Run a pass over the renamed tree and the repository that reads unsettled files again. This takes the place of the kernel's [write-back](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters). Git commands in other workspaces of the copy can disturb the Git state, so the pass is repeated up to 3 times until it keeps still. After that the takeover goes on with what the store has.
> 4. Make the workspace read-only in the store and go on as on a mount: upload, store the `QuarantineRecord`, and give the workspace up. Then delete `worktrees/<ws>/` from the disk, or set aside what of it the store does not have.
>
> If step 3 fails, the edits stay in the directory and the next heartbeat goes on there. What a program writes after step 3 is only in that directory. `status` names files that differ from what was stored, and [the end](#the-end) keeps them. A workspace without edits is noted as `ended` and deleted under the same rule, before the store shows the tree of the new holder: what is noted of the old files would be gone after that. The tree of the new holder is not shown on the disk. Attaching the workspace again, also if that is refused because another host has it, first ends the directory in quarantine under the same rule, and then copies the workspace in anew. So does `quarantine delete`.
>
> `kleya space quarantine list` and `delete` work. `restore` into a workspace that is a copy is refused with exit `2`: it would have to put files in the place of those that a program may be writing. It runs on a host with a mount.
>
> ---
>
> ## Plaintext on the disk
>
> Under a mount, the disk has only ciphertext, and its key exists only in memory. **A copy is plaintext:** the files of the workspace, the whole history in `repo/`, and `shared/`. Whoever can read the disk can read them: root, a backup or image of the disk, and the provider of the machine. If the platform encrypts the disk, the provider's service still opens it, also with a key that the customer manages. A daemon that is killed leaves the files there, and a grant that ends or is revoked removes them only if the daemon runs. Deleting frees the blocks and does not overwrite them. The bucket, the network and the local store are encrypted as before, and synced credentials stay in memory.
>
> The operator is told at each attach, on stderr. The reason comes from the Node and is [escaped](../../design-guidelines.md#text-from-other-hosts):
>
> ```text
> node 'dev' cannot mount a Space (Protocol not supported)
> space 'work': copied to /home/ec2-user/space/work, 2.1 GiB in 48,210 files
> files there are not encrypted; root and whoever has the disk can read them until the Space is unmounted
> ```
>
> ### The end
>
> `kleya space unmount`, `ws release`, the end of a grant and a stop signal end a copy, or one workspace of it. On a copy, these steps take the place of steps 1 and 2 of [every teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry):
>
> 1. Run a pass and flush. If the pass could not store a file with content, or the Git state, `unmount` and `ws release` without `--force`, `--offline` or `--discard` exit `74` with its name, and nothing has changed. `unmount --offline` and the end of a grant do not flush.
> 2. Run a second pass. If it finds an edit, a program is still writing. `unmount` and `ws release` without `--force`, `--offline` or `--discard` then exit `74` like for a busy mountpoint and name the file, and nothing has changed. In all other cases the edit is in the store now, and is flushed if there is a grant. No other pass begins after this one, also not for a `ws flush`, which then exits `74`: an edit that is stored after the last flush of its workspace would be released as if it were in the bucket.
> 3. Release the workspaces, or keep the [local store](05-loopback-nfs-and-recovery.md#retained-local-store), as for a mount. If this fails, the copy stays as it is.
> 4. Note the trees as `ended` and rename them to `.kleya/ended/`, so that no new program finds them. No pass reads them any more.
> 5. Delete each file whose state is the one that the store has noted. An [unsettled](#changes-without-a-new-time) file can have changed without a new time, so it is compared with the store first. A program can replace a file in the very moment of its deletion. So each file first gets a name in `.kleya/` that no program knows, and is looked at again there. If it is not the one that was looked at before, it goes back to its path. If its path has yet another file by then, it becomes `.kleya/ended/kept-<n>`, and both stay. What a program puts at the path from then on is a file of its own and stays as well. A directory whose mode shuts out its owner is opened for that. Then delete what passes skip (ignored directories, sockets, and lock and unfinished files of Git), then `shared/`, and `copy.json` last. This includes `ws/.quarantine/`. When one workspace of several ends, only its tree and `worktrees/<ws>/` go.
>
> **A file that differs is not deleted.** If the passes could not take over a file, or a program has changed one since, it stays with its path in `.kleya/ended/`. The command says so and exits `74`, `status` names it, and `copy.json` and the local store stay, with `flushed` false. So `kleya terminate` asks before it ends the Node. Only a write to a file that is still open, after the last look at it, is lost, as it would be after any deletion. The user copies such files out and ends the copy with `unmount --discard`, which deletes everything, also without a grant.
>
> **Kept files do not stand in the way.** After a `ws release` the rest of the copy goes on, and after the end of a grant the next one can go on with the copy. If the workspace is attached here again while files of it are kept, what is left of its tree becomes `.kleya/ended/kept-<n>/`, and the workspace is copied in beside it.
>
> With `--offline`, or when a grant ends, the edits are in the encrypted store and the plaintext is gone. The next attach copies the workspace in from that store. After a pause of the lease, the last pass of a grant takes over edits all the same, because it changes only the local store.
>
> ---
>
> ## Restarts
>
> A daemon that has crashed leaves the files and its store. Programs go on, and nothing is brought back until the Space is attached again. As the grant is only in memory, the operator has to do that, as with a mount. The daemon then goes on from the [state of each tree](#copying-in), also if the attach is refused because another host holds the workspace, runs a pass before anything else, and [resumes the store](05-loopback-nfs-and-recovery.md#retained-local-store). Edits made without a daemon are therefore edits like any other, as long as the host has not been restarted. If another host has taken the workspace meanwhile, they go to quarantine.
>
> **A copy belongs to the boot in which it was made.** After a power failure the disk can have an older version of a file than the store: the store was synced, and the pages of the file were not. Nothing on the disk tells an older file from a newer one, because even its times can be older or newer than its content. A pass would take the older file for an edit, and replace the newer content in the store and then in the bucket. So the daemon compares the `boot_id` in the record with `/proc/sys/kernel/random/boot_id`. If they differ, **no pass ever reads these trees again**, whatever ended the last boot:
>
> 1. Note each tree as `ended`, and rename it to `.kleya/ended/`.
> 2. Delete each file that is as the store has noted it. The store has this version or a newer one.
> 3. Keep every other file in `.kleya/ended/kept-<n>/`, and name it in `status` as `kept`. It is an edit that no pass had seen, or an older version. The user decides, and nothing is lost either way.
> 4. Write the new `boot_id` to the record, and copy the trees in anew from the store, with all edits that it has. The `copy-id` stays.
>
> Until then `status` works without a key and without a daemon: it says that the store is kept, that `flushed` is false, and where the files are.
>
> If the directory of a copy is gone, or nothing but its own empty directories is left, the copy is forgotten with a warning, and copied in anew from the store. That is no deletion.
>
> A `copy.json` without a store is what somebody has left who deleted the store by hand. Nothing says which files are stored, so the attach fails with `Validation` and names the directory. `unmount --discard` deletes it. The reverse is refused too, with a mount and with a copy: a store that notes the files of a copy which no `copy.json` names. Nothing would keep what it notes in step with the files.
>
> **The store of a copy.** While the Space is a copy, `store move` is refused as for a mount, and names the commands that end the copy, move the store and make the copy again. The same holds after the end of a grant that has left files, while the daemon still has the store open. A `store_dir` that has been changed does not keep `mount --copy` from renewing the grant, also of a copy that the daemon still reads after a restart, or could not read. Files that are `left` do not stop a move once no daemon has the store open: the noted states go with the store, and the next attach goes on from the new place. If the place of the store is missing, for example because its disk is not connected, the attach fails and names it, and the files and their record stay as they are.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The trial tells the hosts apart. Measured on 2026-12-26 with `nfs-utils` of Amazon Linux 2023: a kernel that can mount answers `Connection refused` after 1.1 s. Without `CAP_SYS_ADMIN` in the bounding set, the answer is `Operation not permitted`, also for root. With `NoNewPrivs`, `sudo` refuses. For NFS version 2, which this kernel lacks, it is `Protocol not supported`, the message that a MicroVM gives for version 3.
> - The order for settling files misses nothing. Measured on 2026-12-26 with Linux 6.18: after it, each of 20 later writes through a mapping changed the time, on ext4, on XFS and on an overlay over XFS. If a program wrote between the write-back and the second reading, a rule without step 1 missed all 30 later writes. On `tmpfs` all stayed unnoticed, and on an overlay with `volatile` some.
> - Whether the upper layer of an overlay is on `tmpfs` cannot be seen from inside a container. Fargate keeps it on the disk of the task.
> - Two listings are enough for renames. Measured on 2026-12-26: while a program moved 400 files one after the other between two directories, 3,541 passes with one listing ended without one of the files, and none with two.
> - `git switch` does not survive a foreign `HEAD.lock`. Measured with Git 2.50: it changes the files and the index first, then fails on the lock and leaves `HEAD` on the old branch.
> - The times for listings were measured on one machine with 16 processors, with everything in memory. A small task is slower, and the gap between passes follows from that.
> - `jj` 0.48 goes on in a colocated workspace in which Git alone has committed and edited meanwhile: it moved to the new `HEAD` and showed the edit.
> - `jj` 0.48 adds an operation head before it removes the old one, merges several heads in its next command, holds `git_import_export.lock` and `working_copy.lock` with `flock` while it moves Git's `HEAD` and writes its operation, and can make its index again. A test with the installed version fails if one of these changes.
> - The clock of the host does not matter. Times of files are compared only for equality. After the clock was set back, a later write could get exactly the noted time again only by an accident of nanoseconds.
>
> **Decisions**
>
> - *Another way into the same store.* **The files are a second front of the local store.** Everything that is hard about Spaces stays in one place and has its tests. Uploading straight from the disk would save the detour, but needs a second flush, fence and recovery.
> - *Look, do not watch.* **Compare the whole tree every few seconds.** `inotify` has a limit on watches that a container cannot raise, drops events when its queue is full, says nothing about mapped writes, and misses files in directories that are created quickly. A full comparison is needed to repair all of that, and is cheap enough to be the only way.
> - *Everything is copied.* **No files on demand and no partial clones.** An agent reads most of a source tree within its first commands, and Git itself needs a complete repository to be shared.
> - *Branches belong to the programs.* **The daemon moves none once a worktree is there, and shows shared values beside them.** Moving a branch safely would mean to hold `HEAD.lock` in every worktree, which breaks a `git switch` halfway. The cost is that a local `main` does not follow the shared one by itself.
> - *A deletion needs proof.* **Two listings, a placed tree and the right `copy-id`.** The absence of a file is the one change that a scan can see by mistake, and the one that destroys work.
> - *Take the directory away.* **Rename a lost workspace instead of making it read-only.** Modes do not stop files that are open, and changing them on 100,000 files takes time in which programs go on. A path that is gone cannot be mistaken for a workspace that is held.
> - *Never delete what is not stored.* **Leave the file and fail.** A copy exists because of what programs write there, so the end is where a silent loss would hurt most.
> - *One boot.* **After a restart of the host the store is the source, and never the disk.** Syncing the file system before each transaction would keep the disk at least as new as the store, but makes every pass wait for all writers of the volume, and one file that is synced too late is enough to lose an edit. A rule for each file would need an order between the two versions, which nothing gives. The cost is small: a Fargate task and a MicroVM never see their disk again after a restart, and on other hosts the few edits that no pass had seen are kept beside the new copy.
> - *Refuse to end under a writer.* **A second pass takes the place of a busy mountpoint.** Moving the trees away before the flush, and back if it fails, would leave more states after a crash.
> - *`jj` as on a mount.* **The daemon takes its files over like those of Git, and only adds operations.** A copy that leaves `.jj/` out cannot be used by people who work with `jj`, and a workspace could not move between a mount and a copy. Merging stays with `jj`, which does it in its next command. A daemon that writes operations itself would depend on the format of one version of `jj`.
> - *Respect the locks of `jj`.* **A pass waits while `jj` holds one.** The order of reading alone keeps every head complete, but it can store a moment in which only Git has moved, and that becomes a divergent change on the next host.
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
> | Hosts without a mount | [Local copy](08-local-copy.md) of the repository and the leased workspaces (Linux) | For Fargate, Lambda MicroVMs and containers; plaintext on the disk, Git and `jj`, limited grants only |

### `.specs/spaces/specs/00-overview.md` → Assumptions (Modify)

Current text:

> - Target Linux Nodes provide `mount.nfs` (`nfs-utils` on Amazon Linux 2023) and passwordless `sudo` for the development user, while macOS hosts provide `/sbin/mount_nfs`.

Becomes:

> - Target Linux Nodes provide `mount.nfs` (`nfs-utils` on Amazon Linux 2023) and passwordless `sudo` for the development user, while macOS hosts provide `/sbin/mount_nfs`. Nodes on which nothing can be mounted need neither and use a [local copy](08-local-copy.md).

### `.specs/spaces/specs/00-overview.md` → Decisions (Add)

> - *Copy where nothing can be mounted.* **Ordinary files on the local disk, kept in step by `kleya-spaced`.** It works in every container and keeps the encryption of the bucket. FUSE, or an NFSv4 server, would work on Lambda MicroVMs, but not on Fargate, and each is a second file server to write and maintain. S3 Files encrypts on the server's side only, so AWS could read the content, and it knows neither leases nor epochs. Moving commits alone would lose the edits between them, and intercepting the system calls of programs fails with static ones.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `COPY_PROBE_TIMEOUT_SECONDS` | `5` | Trial whether the host can mount |
> | `MOUNT_REASON_CHARS_MAX` | `1_024` | Characters of the reason in `MountSupport` |
> | `COPY_FILES_MAX` | `1_000_000` | Names that are copied in for one attach, Git objects included |
> | `COPY_FETCHES_MAX` | `64` | Chunks that are asked for ahead while copying in |
> | `COPY_FETCH_RETRY_MS` | `1_000` | Time between two tries for a chunk that the bucket does not give, while copying in |
> | `COPY_CLOCK_WAIT_MS` | `1_000` | Longest wait, at a write-back, for the clock of the file system to pass the times of the files |
> | `COPY_PASS_GAP_MIN_SECONDS` | `2` | Shortest time between two passes |
> | `COPY_PASS_GAP_FACTOR` | `10` | That time as a multiple of the last pass, and between two readings of one file |
> | `COPY_PASS_GAP_MAX_SECONDS` | `30` | Longest time between two passes |
> | `COPY_SETTLE_SECONDS` | `60` | Shortest time between two write-backs in the background |
> | `COPY_READ_ATTEMPTS_MAX` | `3` | Readings of a file, or of the Git state, that changes, in one pass |
> | `COPY_JJ_LOCK_WAIT_MS` | `100` | Time between two attempts of a pass that a command waits for, while `jj` holds a lock |
> | `COPY_JJ_HOLD_SECONDS` | `10` | Longest time for which a pass makes `jj` wait, below half of `COPY_LAST_PASS_TIMEOUT_SECONDS` |
> | `COPY_UNSTEADY_SECONDS` | `60` | Time after which a file that never keeps still is stored as it was read |
> | `COPY_FLUSH_PASS_TIMEOUT_SECONDS` | `600` | Pass of `ws flush`, `ws release` and a plain `unmount` |
> | `COPY_LAST_PASS_TIMEOUT_SECONDS` | `45` | Both last passes together after a stop signal, at the end of a grant and with `--force` |
> | `COPY_SILENCE_SECONDS` | `60` | Time without an answer of the daemon after which `exec` says that edits are not being stored |
> | `COPY_PROBLEMS_MAX` / `COPY_PROBLEMS_BYTES_MAX` | `64` / `8_192` | Files that `Status` names, and the length of their paths together. It counts all, and names those whose content would be lost before others |
> | `COPY_ERROR_CHARS_MAX` | `1_024` | Characters of the last error in the status of a copy |
> | `COPY_RECORD_BYTES_MAX` | `32_768` | Largest `copy.json` that is read |
> | `COPY_KEPT_ASIDE_MAX` | `10_000` | Names `kept-<n>` for files and trees that stay in `.kleya/ended/` and cannot keep their path |
>
> Compile-time assertions keep `COPY_PASS_GAP_MIN_SECONDS` below `COPY_PASS_GAP_MAX_SECONDS`, that at or below `FLUSH_DELAY_MAX_SECONDS`, `COPY_PROBE_TIMEOUT_SECONDS` below `IPC_TIMEOUT`, `COPY_JJ_HOLD_SECONDS` below half of `COPY_LAST_PASS_TIMEOUT_SECONDS`, `COPY_LAST_PASS_TIMEOUT_SECONDS` at or below half of `SPACE_STOP_TIMEOUT_SECONDS`, and `COPY_PROBLEMS_BYTES_MAX` below a quarter of `FRAME_MAX`, because `kleyad` forwards the answer.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`MountSupport`** — what `EnrollInfo` says of the host: `result` (`yes`, `impossible` or `failed`) and a `reason` for the last two.
> - **`LocalCopyRecord`** — plaintext `0600` file `<state_dir>/<space>/copy.json` for a [local copy](08-local-copy.md#what-is-on-the-disk), holding `version` (`1`), `space_id`, the absolute `path` of the copy, its random `copy_id`, and the `boot_id` of the kernel under which it was made. After a restart of the host its files are [not read any more](08-local-copy.md#restarts).
> - **`LocalCopyStatus`** — what `Status` says of a local copy: its `path`, its `state`, the workspaces that are still being copied in, those that could not be, files and bytes so far and in all, the end and length of the last pass, the number of problems with the first of them, and the last error. A `CopyProblem` is a `path` with a `reason`: `no-content`, `unsupported-name`, `too-large`, `unreadable`, `other-mount`, `changing`, `not-stored-here` or `kept`.
>
>   | `state` | Meaning |
>   |---|---|
>   | `copying` | No workspace is there yet |
>   | `ready` | A workspace is there, and the last pass succeeded |
>   | `failing` | A workspace is there, and the last pass failed. Edits may be on the disk only |
>   | `failed` | Copying in has failed, and nothing is there |
>   | `ending` | Files are being deleted |
>   | `kept` | The copy has ended, and files that are not in the store are left |
>   | `left` | A daemon has ended without ending the copy. The Space has to be attached again |

### `.specs/spaces/specs/02-namespace-and-vcs.md` → introduction (Modify)

Current text:

> Every host mounts a Space as a single directory tree divided into the four consistency slices

Becomes:

> Every host that can mount shows a Space as a single directory tree divided into the four consistency slices

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Add)

After the paragraph "`repo/.git` is an empty bare repository":

> **Without a mount.** A host that cannot mount has `repo/.git/`, `repo/.jj/`, its leased workspaces and a read-only `shared/` as ordinary files. What differs from a mount is in [`08-local-copy.md`](08-local-copy.md).

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Coordination in `shared/` (Add)

At the end of the list under **Claims**:

> - **Without a mount.** A host with a [local copy](08-local-copy.md) can neither take nor see claims, because a file that is created on its disk decides nothing. Whoever gives work to an agent there takes the claim for it.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Modify)

Current text:

> The grant for the owner's own mount is not limited to workspaces. `--ws` names the workspace to attach and does not narrow it, because this machine can sign any grant.

Becomes:

> The grant for the owner's own mount is not limited to workspaces. `--ws` names the workspace to attach and does not narrow it, because this machine can sign any grant. With `--copy`, the grant is [limited](#what-a-grant-for-a-node-allows) to the workspace in `--ws`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → What a grant for a Node allows (Add)

> **Local copies.** `kleya` reads `mount_support` from `EnrollInfo` before it signs. For a host that gets a [local copy](08-local-copy.md), it signs only grants that are limited to workspaces. `--shared-write` is refused there with `ConfigInvalid` (2), and nothing is signed. The daemon refuses an unlimited grant for a copy with `Validation`, also as a new grant for a copy that exists, and the last grant goes on.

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
>                    [--mountpoint <path> | --no-mount] [--lease-mode strict|optimistic]
> ```

Becomes:

> ```text
>                    [--mountpoint <path> | --no-mount] [--copy] [--lease-mode strict|optimistic]
> ```

In the same section, current text:

> **Default lease mode.** `kleya space mount` defaults to `optimistic`: it runs on an operator's own machine,

Becomes:

> **Default lease mode.** `kleya space mount` defaults to `optimistic`, or with `--copy` to `strict`: it runs on an operator's own machine,

Current text:

> A program started by `kleya node harness` is not watched in this way. It gets read-only errors from the mount.

Becomes:

> A program started by `kleya node harness` is not watched in this way. It gets read-only errors from the mount, and on a [local copy](08-local-copy.md#when-another-host-takes-the-workspace) it finds that its directory was moved.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Local copies (Add)

A new section after "Single quarantines":

> ## Local copies
>
> What a [local copy](08-local-copy.md) changes for each command:
>
> | Command | On a copy |
> |---|---|
> | `mount --copy` | Needs `--ws`, and signs a grant for that workspace only. It ends when the files are there |
> | `attach --node`, `launch --space`, `node harness --space` | Use a copy by themselves if the Node reports that a mount is impossible. `--mountpoint` names the directory. They end when the files are there, and show the progress on stderr. If copying fails, they exit `74` with the reason |
> | `status` | A line `copy path=<path> state=<state> copying=<workspaces> failed=<workspaces> files=<n> bytes=<n> last_pass=<time> pass_ms=<n> problems=<n> last_error=<error>`, and one line `copy-problem reason=<reason> path=<path>` for each that is named. Without a daemon, `state=left` and the path come from `copy.json`. `--json` has them as `copy` ([`LocalCopyStatus`](canonical-types.schema.json)). `mounted` is false |
> | `ws attach` | Copies one more workspace in, and ends when it is there |
> | `ws flush` | Runs a pass and flushes, with [this promise](08-local-copy.md#what-ws-flush-promises) |
> | `ws release`, `unmount`, `daemon stop` | [End the copy](08-local-copy.md#the-end), or that of the workspace, and delete its files |
> | `ws list`, `verify-commit`, `sign-commit`, `creds`, `artifact list`, `quarantine list`, `quarantine delete` | The same |
> | `exec` | Is watched in the same way. It waits while its workspace is still copied in. If that has failed, it starts nothing and exits `74` with the reason |
> | `artifact publish`, `artifact get`, `quarantine restore`, `scratch` | Exit `2` and say that they need a host with a mount |
> | `gc`, `recover`, `members`, `revoke`, `rotate-keys` | Do not use a mount |
>
> Wherever a command asks whether a Space is mounted, such as `kleya terminate`, `kleya node harness --space` or `kleya update`, a copy in any state but `failed` and `left` counts as a mount.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

Becomes:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted or copied) |

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Add)

> **A Node that cannot mount** gets the Space as a [local copy](../../spaces/specs/08-local-copy.md) at the same path. `kleya` learns this from the Node before it signs the grant, prints it on stderr, and waits until the files are there before it starts a shell, harness or job. If `--shared-write` was given, the Space is not attached and the command exits `2`. A Node that was just launched stays, and the message says so.

### `.specs/07-error-model.md` → mapping to exit codes (Modify)

Current text:

> A Space mount or unmount command that fails, times out or finds the mountpoint busy returns `Io` (74).

Becomes:

> A Space mount or unmount command that fails, times out or finds the mountpoint busy returns `Io` (74). `kleya space mount` on a host that can never mount returns `ConfigInvalid` (2) and names `--copy`. A [local copy](spaces/specs/08-local-copy.md) from which a file could not be stored, or whose last files were kept at its end, returns `Io` (74) with their names.

### `.specs/08-testing.md` → coverage list (Add)

> - Verify local copies of a Space on an ordinary Linux host: each row of the test for a mount; an attach that fails, is stopped or is killed at every step leaves neither a visible part nor, after the next attach, a held lease or a deletion; every kind of change reaches the bucket, also one that keeps size and modification time or goes through a mapping; a file that is renamed once during a pass is in every snapshot, or `ws flush` names it; a tree or disk that is gone deletes nothing; with the daemon killed at each step of a pass, no snapshot has a ref without its objects; Git and the daemon change refs at once, no commit is lost and no branch moves by itself; every snapshot that is taken while `jj` runs opens with `jj`, and operations that arrive meanwhile are neither lost nor stop a command; a takeover, a pause, the end of a grant and `SIGTERM` keep every edit made before them; nothing is deleted that is not in the store. A mount gives the same results in the existing suites, which this feature does not change. The same tests run in a container without `CAP_SYS_ADMIN`.

---

## Type changes

`spaces/specs/canonical-types.schema.json`. In `SpaceIpcResponse`, `enroll-info` gets the optional `mount_support` (`MountSupport`), and `status` the optional `copy` (`LocalCopyStatus`). In `SpaceIpcRequest`, `attach-grant` gets the optional `copy` (boolean, default `false`). A daemon that does not send `mount_support` is an earlier one: `kleya` attaches as before and refuses `--copy` with `ConfigInvalid`, naming the command that updates it. `kleya` sends `copy` only if it is true. No field is removed. Both sides refuse fields that they do not know, so an earlier `kleya` cannot attach a Space on a host whose daemon sends `mount_support`, and has to be updated first.

```json
{
  "$comment": "Folds into the spaces canonical-types.schema.json. New: MountSupport, LocalCopyRecord, CopyProblem, LocalCopyStatus. Changed: enroll-info gains mount_support, attach-grant gains copy, status gains copy.",
  "$defs": {
    "MountSupport": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "result"
      ],
      "properties": {
        "result": {
          "enum": [
            "yes",
            "impossible",
            "failed"
          ]
        },
        "reason": {
          "type": "string",
          "minLength": 1,
          "maxLength": 1024
        }
      },
      "if": {
        "properties": {
          "result": {
            "const": "yes"
          }
        }
      },
      "else": {
        "required": [
          "reason"
        ]
      }
    },
    "LocalCopyRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "version",
        "space_id",
        "path",
        "copy_id",
        "boot_id"
      ],
      "properties": {
        "version": {
          "const": 1
        },
        "space_id": {
          "$ref": "#/$defs/SpaceId"
        },
        "path": {
          "type": "string",
          "pattern": "^/",
          "maxLength": 4096
        },
        "copy_id": {
          "type": "string",
          "pattern": "^[0-9a-f]{32}$"
        },
        "boot_id": {
          "type": "string",
          "pattern": "^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$",
          "description": "/proc/sys/kernel/random/boot_id when the copy was made."
        }
      }
    },
    "CopyProblem": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "path",
        "reason"
      ],
      "properties": {
        "path": {
          "type": "string",
          "minLength": 1,
          "maxLength": 4096,
          "description": "Below the root of the copy. Bytes that are not UTF-8 are replaced."
        },
        "reason": {
          "enum": [
            "no-content",
            "unsupported-name",
            "too-large",
            "unreadable",
            "other-mount",
            "changing",
            "not-stored-here",
            "kept"
          ]
        }
      }
    },
    "LocalCopyStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "path",
        "state",
        "copying",
        "files",
        "bytes",
        "files_total",
        "bytes_total",
        "problem_count",
        "problems"
      ],
      "properties": {
        "path": {
          "type": "string",
          "pattern": "^/",
          "maxLength": 4096
        },
        "state": {
          "enum": [
            "copying",
            "ready",
            "failing",
            "failed",
            "ending",
            "kept",
            "left"
          ]
        },
        "copying": {
          "type": "array",
          "items": {
            "$ref": "#/$defs/WorkspaceName"
          }
        },
        "failed": {
          "type": "array",
          "description": "Workspaces that could not be copied in. last_error says why.",
          "items": {
            "$ref": "#/$defs/WorkspaceName"
          }
        },
        "files": {
          "type": "integer",
          "minimum": 0
        },
        "bytes": {
          "type": "integer",
          "minimum": 0
        },
        "files_total": {
          "type": "integer",
          "minimum": 0
        },
        "bytes_total": {
          "type": "integer",
          "minimum": 0
        },
        "last_pass_at": {
          "type": [
            "integer",
            "null"
          ],
          "minimum": 0
        },
        "last_pass_ms": {
          "type": [
            "integer",
            "null"
          ],
          "minimum": 0
        },
        "problem_count": {
          "type": "integer",
          "minimum": 0
        },
        "problems": {
          "type": "array",
          "maxItems": 64,
          "items": {
            "$ref": "#/$defs/CopyProblem"
          }
        },
        "last_error": {
          "type": [
            "string",
            "null"
          ],
          "maxLength": 1024
        }
      }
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
| `space-core` | Everything | Pure decisions: `local_copy.rs` compares a listing with noted states, orders a pass, decides what counts as deleted, and moves a tree from state to state. `mount_support.rs` reads the result of the trial. The limits |
| `space-nfs` | `EncryptedLocalStore`, `SpaceVfs`, extents, edit marks, capture and quarantine. Not used in a copy: `server.rs`, `rpc.rs`, `peer.rs`, `mount.rs` | `vfs/taken_over.rs` and `vfs/taken_over/`: changes read from a disk, in batches, with the checks and marks of the calls for clients. `storage/on_disk.rs`: a field `on_disk` in `StoredInode` for the noted state, and the state and number of each tree. `mount/trial.rs`: the trial |
| `space-daemon` | Attach, flush, heartbeats, takeover, contributions, publication, teardown | `local_copy/` with `place.rs` (store to disk), `pass.rs` (disk to store) and `refs.rs` |

- **The seam exists.** `OsMounts` in [`os_mount.rs`](../../crates/space-daemon/src/os_mount.rs) has `prepare`, `mount`, `write_back`, `unmount` and `force_unmount`. Contributions, release, fence, pause, narrower grants and teardown all call `write_back` first (`try_write_back` in [`teardown.rs`](../../crates/space-daemon/src/service/teardown.rs)). For a copy that is a pass. `AttachedSpace.nfs` becomes an enum of a mount and a copy, and `mounted_at()` answers for both, because Git commands of the daemon need the path. `UNMOUNT_LIMIT` applies to mounts only.
- **Changes like those of a client.** `SharedChange` in [`contributed.rs`](../../crates/space-nfs/src/vfs/contributed.rs) shows how to change many names in one transaction. It sets no edit marks and asks no `LeaseGate`. The new code has to set the marks. It does not ask the gate, which only knows pauses, and a pause does not stop a pass. Whether a workspace is fenced or released, `SpaceVfs` knows itself.
- **Git commands.** `RepoTools` in [`tools.rs`](../../crates/space-daemon/src/contributions/tools.rs) works on a path. `MountUse::begin` is the place to bring new objects to the disk first. `install_pack` in [`apply.rs`](../../crates/space-daemon/src/contributions/apply.rs) lets Git write a pack through the mount and then marks it in the store, so on a copy the pack has to be taken over in between. `git_command` already runs without hooks, the user's config and the environment of the daemon, and `git update-ref` has to go through it too, because programs can change `repo/.git/hooks/`.
- **File access.** Walk, write, rename and delete with `openat`, its relatives and `O_NOFOLLOW`, do not leave the device, and set modes on the descriptor so that the `umask` has no effect. `InodeEntry::validate` refuses names with `/`, `.` and `..`. On a mount the kernel stands behind that check. On a copy nothing does, so test it with a hostile snapshot. `nix` is there with the feature `fs`. The daemon must not run as root if programs do not.
- **Signals.** The unit order on Nodes without systemd belongs to the [AWS backends](#other-change-specs).

### Pull requests

Each can be tested on an ordinary Linux host without AWS. The store is `space-core::fakes` or MinIO, and the daemons are real ones on loopback. Until C6 a copy needs `--copy`, which is hidden in the help, and it is only for tests. The message of exit `2` therefore names `--copy` from C6 on, and until then only the reason. It also names `kleya space daemon stop`, because the daemon goes on running with its answer, and a host that has been repaired is tried again only by a new one.

| PR | Content | After | Tests |
|---|---|---|---|
| C1 | Whether the host can mount, `mount_support`, exit `2` of `mount` | — | A mount of version 2 stands for a kernel without a client; `setpriv` without `CAP_SYS_ADMIN`, and without `mount.nfs`; no new privileges; `sudo` missing; an answer just below and at `COPY_PROBE_TIMEOUT_SECONDS`; `failed` and then `yes` |
| C2 | Decisions in `space-core` | — | Tables and generated histories: each attribute changed alone; names that appear and vanish between two listings; a crash in each state of a tree; gap at 0, 199, 200, 201 ms, 2,999, 3,000 and 3,001 ms |
| C3 | Taking over in `space-nfs` | — | Same store content as after the same calls over NFS; refused while fenced or not leased; power failure after each transaction; full volume |
| C4a | The engine: copying in, passes for workspaces and repository, settling and the end, as a library of `space-daemon` that nothing calls yet | C1–C3 | [Below](#boundary-and-failure-tests), on real files with real Git and a real local store |
| C4b | `--copy`, the record with its `boot_id`, `ws flush`, the end, `status`. An attach over a copy that a daemon has left is refused, in the same boot or a later one. So is a workspace that comes with branches and commits of another host, also of an earlier copy on the same one. A copy and the place of a local store, which `store_dir` can name, are never inside one another, and `store move` waits for the end of the copy | C4a | [Below](#boundary-and-failure-tests), with real daemons |
| C5a | Attaching a workspace again that another host had taken, which C4b refuses while its old files are there, because a pass would take them for edits. Fence, pause, narrower grant, expiry, `SIGTERM`, crash and resume, with the rule for [another boot](#restarts). A copy that was left goes on after `store move`, and waits if the disk of its store is missing | C4b | A crash after each step, also of a takeover and of the end of a grant; the store moved, or its disk missing, while no daemon ran; edits made while no daemon ran; a program that goes on writing |
| C5b | Refs and objects of others, with which a workspace can be copied in that has them | C5a | Two hosts, one with a mount and one with a copy: commits, index, an unfinished rebase and a contributed pack cross in both directions; Git changes refs while the daemon writes its own 1,000 times |
| C5c | [`jj` in a copy](#jj-in-a-copy-c5c) | C5b, and pull requests J0 and J2 of [`jj_first_class`](merged/2026-12-27-jj_first_class.md#pull-requests) | [Below](#jj-in-a-copy-c5c) |
| C6 | `attach`, `launch` and `harness` choose the form, `exec` waits and warns, `shared/`, documentation and skill | C5c | `unified_cli` against loopback daemons; the whole path in a container without `CAP_SYS_ADMIN` |

C1, C2 and C3 can start at once. Live runs on Fargate and a MicroVM belong to the pull requests of the AWS backends.

### `jj` in a copy (C5c)

**Code.** In `space-core`, `git_part` and `Part` of `local_copy/rules.rs` sort the paths. `Part::Foreign(Jj)` goes, and the files get the parts of the [table](#jj): object, Git state, or skipped. In `space-daemon`, `local_copy/pass/git.rs` reads the additional state and tries the locks, and `local_copy/objects.rs` lists `op_store/` and `store/extra/` with the Git objects. Copying in writes them in the given order. `restore_operations` in `contributions/restore.rs` replaces heads in the store of a mount; on a copy the same decision only adds files. The refusal of a workspace without a Git worktree in `service/copy.rs` goes, and so do the reason `jj` of `CopyProblem` and the line of `status` that `jj` is not available.

If the pull request gets too large, split it: first the disk to the store, with a workspace that only this host has used, and then what arrives from others. Until the second part, a workspace that comes with operations of another host is refused, as C4b did for branches.

**Tests:**

- Everything that C5a and C5b test with Git, also with `jj` 0.48.0: with and without a Git worktree, between a mount and a copy in both directions. Bookmarks, also one that was pushed to a remote, the operation log, a conflict, an unfinished file, and a description that was edited but not committed arrive. `jj status` reads no unchanged file again.
- Passes without a pause while `jj` commits, moves bookmarks and rebases for 30 s: each snapshot opens with `jj status`, has no divergent change that the source lacks, and passes `git fsck --connectivity-only`. The same with the locks ignored has to fail, or the test proves nothing.
- `jj` in a loop without a pause for longer than `COPY_UNSTEADY_SECONDS`: a state is stored after that time, no `jj` command fails, and none waits longer than `COPY_JJ_HOLD_SECONDS`. The same with a loop of `git commit`: `status` says `changing`, and the last state stays whole. `ws flush` and `SIGTERM` beside both.
- A lock that `jj` holds for longer than all attempts; a lock file that `jj` removes and makes again between opening and locking it; the lock files left by a killed `jj`; a lock held during `ws flush` one below and above `COPY_FLUSH_PASS_TIMEOUT_SECONDS`, with a paused clock.
- The cases 2 to 7 of [`jj_first_class`](merged/2026-12-27-jj_first_class.md#what-was-shown) with a copy in place of L, and a home directory that cannot be written.
- A workspace arrives with operations while `jj` runs in another one, and both have moved a branch: no command fails, and every commit of both sides is visible. The same with a daemon that is killed after each file it writes.
- `kill -9` of `jj` at random, then a pass, and the workspace goes on elsewhere.
- Takeover, narrower grant, end of the grant, `SIGTERM`, and a new boot while `jj` runs: every operation that had ended before is in the store or the quarantine.
- An edit of the same size in the same millisecond as the last snapshot of `jj` is not missed after copying in. `jj util gc`, `jj op abandon`, an empty `repo/.jj/repo/`, a `jj` repository of its own in a workspace, and `jj workspace add` in `ws/` (refused by the mode) and outside.

**What was tried** on 2026-12-27 with `jj` 0.48.0 and Git 2.50.1, on XFS with Linux 6.18. No copy has served `jj` yet: the passes were a script of 45 lines that reads in the order of the spec and writes a second tree.

| Question | Result |
|---|---|
| Order of writing: `strace -f` of `jj describe` in a colocated workspace | Locks `git_import_export.lock` and `working_copy.lock`; Git objects; `refs/jj/keep/`; table and its head in `store/extra/`; Git's index; view; operation; index of `jj`; new head added, old one removed; `tree_state`; `checkout`; locks removed. A second transaction writes its commits, refs and tables before it has the lock, and nothing names them yet |
| 418 passes in two runs of 30 s, while `jj commit` ran without a long pause, in the given order and with the locks | 284 snapshots, all whole. The other 134 passes ended because the state did not keep still, 122 of them with only 0.05 s between two commands |
| 249 passes without the locks | 8 snapshots with a divergent change |
| 257 passes that read the state after the objects, with no second reading | 25 broken and 2 stale |
| Operations arrive while `jj` runs: the script below, with 40 arrivals during 117 commands | No failed command, no lost operation, one head at the end |
| Operations arrive that name a branch with another value here, without the managed setting | Without a ref for that value `jj` hid its three commits. With `space-diverged/` first, all are visible |
| 77 times `kill -9` of `jj` | No edit lost. 3 stale working copies, repaired by `jj workspace update-stale`. One kill left Git's `index.lock`, after which 10 commands failed until it was deleted |
| Another process holds one of the two locks shared for 1.5 s | `jj commit` waited for it and then succeeded, with each of them. It removed the lock file afterwards |
| Times | Without the old time of `tree_state`, an edit in the same millisecond was missed. With all times kept, `jj` read no file again |
| Missing files | Without the index and `workspace_store/index` everything works but `jj workspace root --name`. Without `index/type`, or without `checkout`, no command works |

The two locks have the same names in the sources of `jj` 0.39.0, 0.43.0 and 0.48.0, and all three use `flock`. The order of writing was watched with 0.48.0 only. So the tests also run once with `JJ_VERSION_MIN` (0.39.0), in workspaces without a Git worktree, because `jj workspace add` of that version has no `--colocate`.

Not tried: passes with other versions of `jj`, a pass that keeps the locks, ext4 and overlay, `jj util gc` during a pass, and a power failure.

This is the script for operations that arrive. The first half makes the layout of a Space with two colocated workspaces, and the tests can use it too:

```bash
#!/bin/bash
# Usage: doc.sh DIR. Two hosts A and B with the layout of a Space. B runs jj without a pause while operations of A arrive.
export JJ_USER=T JJ_EMAIL=t@example.com JJ_CONFIG=/dev/null GIT_CONFIG_GLOBAL=/dev/null; R=$1; W=$R/A; J=$W/repo/.jj/repo
mkdir -p "$W/ws" "$R/seed/.jj/working_copy"; cd "$W" || exit
git init -q --bare -b main repo/.git; git -C repo/.git config core.repositoryformatversion 1; git -C repo/.git config extensions.relativeWorktrees true
mkdir first; (cd first; jj git init --quiet --no-colocate --git-repo ../repo/.git; jj workspace forget --quiet)
mv first/.jj repo/.jj; rm -r first repo/.jj/working_copy; printf ../../../.git > repo/.jj/repo/store/git_target
cd "$R/seed/.jj"; printf %s "$J" > repo; printf local > working_copy/type; op=$(ls "$J/op_heads/heads" | grep -v lock)
{ printf '\x12\x40'; printf %s "$op" | xxd -r -p; printf '\x1a\x0akleya-seed'; } > working_copy/checkout
for w in a b; do (cd "$R/seed"; jj workspace add --quiet --colocate -r 'root()' --name $w "$W/ws/$w"); done
(cd "$W/ws/a"; echo x > x; jj commit --quiet -m base); cp -a "$W" "$R/B"
give() { # only adds, and the operation heads come last
  rsync -a --ignore-existing --exclude '.tmp*' repo/.git/objects "$R/B/repo/.git/"
  for d in extra extra/heads; do rsync -dt --ignore-existing --exclude lock --exclude '.tmp*' "repo/.jj/repo/store/$d/" "$R/B/repo/.jj/repo/store/$d/"; done
  heads=$(ls repo/.jj/repo/op_heads/heads | grep -v lock); rsync -a --ignore-existing --exclude '.tmp*' repo/.jj/repo/op_store "$R/B/repo/.jj/repo/"
  for h in $heads; do : > "$R/B/repo/.jj/repo/op_heads/heads/$h"; done; }
(cd "$R/B/ws/b"; until [ -e "$R/stop" ]; do echo $((i++)) > n; jj commit --quiet -m "b $i" || echo FAILED; done) > "$R/log" 2>&1 &
cd "$W"; for i in $(seq 40); do (cd ws/a; echo $i > n; jj commit --quiet -m "a $i"); give; done; touch "$R/stop"; wait
cd "$R/B/ws/b"; jj status > /dev/null; all() { jj op log --no-graph -T 'id ++ "\n"' | sort; }
echo "failed: $(grep -c FAILED "$R/log"), lost operations: $(comm -23 <(cd "$W/ws/a"; all) <(all) | wc -l), heads: $(ls ../../repo/.jj/repo/op_heads/heads | grep -vc lock), commits of a: $(jj log --no-graph -r 'description(glob:"a *")' -T '"x\n"' | wc -l)"
```

### Boundary and failure tests

- `COPY_FILES_MAX` and the free space: one below, equal, one above. A copy that grows beyond `COPY_FILES_MAX` afterwards goes on. A volume that fills up during the copy, and one that a program fills during a pass, on a small loop device.
- A file that is written with its old size and modification time; replaced by a rename; changed through a mapping after it was read, after it was settled, and between the write-back and the second reading; changed in the same tick; changed on every reading; growing without end. On ext4, XFS and an overlay. `tmpfs` and `volatile` are refused.
- `COPY_READ_ATTEMPTS_MAX`, `COPY_UNSTEADY_SECONDS`, `COPY_SETTLE_SECONDS`, `COPY_SILENCE_SECONDS`, `COPY_FLUSH_PASS_TIMEOUT_SECONDS` and `COPY_LAST_PASS_TIMEOUT_SECONDS` one below, equal and one above, with a paused clock. `COPY_PROBLEMS_MAX` and `COPY_PROBLEMS_BYTES_MAX` too, with an answer that `kleyad` can forward.
- File to directory and back, file to link, a link that leads out of the workspace, a directory that a program replaces by a link during a pass, during copying in and during the end, names that differ in case, empty directories, mode `0000`, a socket, a pipe, a name that is not UTF-8, a mounted file system in the workspace.
- A program that renames files between directories without a pause: every file that was renamed once during a pass is in the snapshot, under its old or its new name or both, or `ws flush` names it and exits `74`.
- The root, `ws/<ws>/`, `repo/` or `.kleya/copy-id` deleted, and an empty disk mounted over the root: the pass fails and the bucket keeps every file.
- A branch switch that replaces 10,000 files, with the daemon killed at random, and `git gc --prune=now`, `git repack -ad`, `git rebase` and `git worktree add` and `remove` outside the copy in a loop beside running passes: every snapshot in the bucket opens, and its refs have their objects (`git fsck --connectivity-only`). `HEAD` and index in a snapshot belong together.
- Two stashes, a tag, `config.worktree` and a submodule with a commit of its own: all are there after `unmount` and a new attach on the same host.
- `target/` with 100,000 files is neither listed nor stored, and costs no pass more than its own entry.
- The end with a program that still writes, in the workspace and in a quarantine directory: nothing that is not in the store is deleted. A daemon that is killed while it deletes: the next one goes on, and no deletion reaches the store.
- `unmount --discard` without a grant, with a wrong `copy-id`, and with a link in the place of the directory: only the copy is deleted.
- A marker value in a workspace file is found nowhere in the state directory and the logs, and nowhere on the disk after a clean end except in free blocks.
- Measured and printed, not asserted: the length of a pass over 100,000 files and 460,000 objects with 1 and 4 processors, copying in at 50 ms per request and 100 Mbit/s, and the time from `git commit` to the ref on another host.

### Other change specs

Each is a proposal of its own. Of `node_agents`, `exec` that starts in the workspace is built, and of `node_library` the model of a Library.

| Change spec | Overlap |
|---|---|
| [`aws_compute_backends`](2026-12-26-aws_compute_backends.md) | Says that Spaces work on EC2 only, and has `spaces: false` for `fargate` and `microvm`, a refusal of `--space` with exit `2`, a Decision against copies and pull request B9. With this change, `NodeBackend.spaces` becomes `mount`, `copy` or `none`. The supervisor gets `kleya-spaced` as a unit for each Space, which starts after and stops after `kleya-noded`, and `SUPERVISE_STOP_SECONDS` (90) has to leave the daemon its own 90 s below the 120 s of ECS. The task or execution role needs the policies for the Space's bucket. The unit runs as the same user as the agents, and not as root. AWS calls a `/terminate` hook in a MicroVM before it ends it; the supervisor should answer it and stop its units then, as after `SIGTERM`. The disk has to hold the Space beside the image: 20 GiB on Fargate unless `ephemeralStorage` is set, 32 GB measured on a MicroVM |
| [`jj_first_class`](merged/2026-12-27-jj_first_class.md) | C5c needs J0, the setting with which `jj` hides no commit because of a missing ref, and J2, with which tags and remote-tracking refs come with a workspace. J1 moves contributions from `refs/remotes/space/` to `refs/space/`. C5c works with both places. Whichever of J1 and C5b is merged second has to use the new name on the page of the copy |
| [`node_agents`](2026-12-26-node_agents.md) | Brings the default mountpoint, `--no-mount`, and `exec` that starts in the workspace. `exec-env` returns `mountpoint`, which for a copy is its path. `--no-mount` and `--copy` exclude each other. Merge it before C6 |
| [`space_repository`](2026-12-26-space_repository.md) | `import` and `ws attach --branch` run Git in the mount. On a copy `import` needs an unlimited grant and is refused. `--branch` works with Git and `jj`, into the empty `ws/<ws>/`. `jj workspace add` writes to `repo/.jj/repo/`, which is on the disk. The repository itself comes from the bucket, because only a host with full access makes one |
| [`space_command_output`](2026-12-26-space_command_output.md) | Changes the output of `attach` and `status`, which get a line for the copy |
| [`spaces_cache`](2026-12-26-spaces_cache.md) | Adds `07-build-cache.md`, hence the number 08 here. Its directory lies outside the mount and works beside a copy. It holds only compiled results. `SCCACHE_BASEDIRS` then has the path of the copy in place of the mountpoint |
| [`packages_outside_the_mount`](2026-12-26-packages_outside_the_mount.md) | Adds `09-host-files.md`. Its settings for pnpm, uv and Cargo are not used on a copy, which is on the local disk already, so `exec` neither creates a directory nor sets their variables there |
| [`node_library`](merged/2026-12-26-node_library.md) | None in the design. It refuses a Library inside a mounted Space, and has to treat a copy the same way |

---

## Merge plan

1. Since C4, [`08-local-copy.md`](../spaces/specs/08-local-copy.md) describes what is built, and lists at its end what is missing. The other pages have what belongs to it. C5c and C6 put the rest of each block in place. C5c also replaces what the pages say against `jj` until then: the row for `.jj/` on the disk, the section `jj`, the reason `jj`, "Git only" and its Decision.
2. Apply each other block to its page, and set that page's `**Date:**` to the merge date. Each pull request may apply the blocks that it implements.
3. Fold the `$defs` into [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), and add the optional properties named in [Type changes](#type-changes) to the variants of `SpaceIpcRequest` and `SpaceIpcResponse`. All of them are there since C4.
4. If `aws_compute_backends` is merged first, change its rows and its Decision on Spaces as [above](#other-change-specs).
5. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD`. Move it to `.specs/changes/merged/` and add one `../` to each relative link.
6. Move its entry in [`.specs/README.md`](../README.md) from Proposed to Merged.

The Decision on NFSv3 and NFSv4 describes what exists and can be merged at once.

---

## Assumptions and open questions

**Assumptions**

- Fargate and MicroVMs behave as probed on 2026-12-26 with platform 1.4.0 and base image `al2023-1` version 4. The probe of the daemon itself has not run on either.
- `syncfs` on the overlay file system of a container writes back the files of its upper layer, as it does on XFS. Measured on an overlay over XFS with Linux 6.18. Pull request C6 checks it in a container, and the AWS backends check it on Fargate, whose mount options are not known.
- The bucket and `kleyad` can be reached from both. A MicroVM on the managed connector has no UDP, so its peers go through a relay.
- AWS documents the `/terminate` hook of a MicroVM. Whether it is called at the 8-hour limit, and how much time it gives, was not measured. Nothing here relies on it.

**Decisions**

- *One form for both backends.* **Copies on Fargate and on MicroVMs.** A file server for MicroVMs would keep the guarantees of a mount there, and Fargate would need the copy all the same.
- *Not for speed.* **Other hosts can use `--copy`, and this change does nothing to make it attractive there.** Checkouts and builds on a slow mount are worth their own work, which should not cost encryption and fencing.
- *Limited grants only.* **`--shared-write` is refused.** Every rule for merging shared data relies on the daemon seeing changes in one store with transactions. The Nodes that need full access are few and can mount.
- *The smallest form that keeps edits.* **Only the workspace, the repository and a view of `shared/`.** The request was to copy the workspace to the local disk. A smaller form, in which agents push commits to a bare repository, would need no passes. It would lose uncommitted edits, the index and unfinished merges when a task ends, and the fence and the quarantine with them.
- *`jj` before C6.* **C6 does not make copies the default on any host before they serve `jj`.** The owner decided on 2026-12-27 that `jj` is supported wherever Kleya touches repositories, because Kleya itself is developed with it. This replaces the earlier Decision that left it out.
- *`jj` waits for the daemon only as a last resort.* **After `COPY_UNSTEADY_SECONDS` without a stored state.** While `jj` ran almost without a pause, 134 of 418 passes gave up. The next one usually succeeded, but nothing guarantees that, and a task that ends then would lose the work since the last stored state. Taking the locks each time would slow down every command.
- *Shared operations of others stay away from a copy.* **Only a workspace that is copied in brings operations.** They name branches that the daemon does not move here, so `jj` would find its bookmarks and Git's branches apart and set the bookmarks back. The shared branches themselves are visible as `<branch>@space-shared`.
- *Nothing new for claims and artifacts.* **`kleya space claim`, and artifacts that pass through the daemon, are left out.** An earlier draft had both. No agent needs them to work in its worktree, and each adds commands, IPC and rules for failures.
- *A Node uses a copy without being asked.* **Only where a mount is impossible, and with the lines on stderr.** They say that the files, and the whole history of the repository, are plaintext on that host. An extra flag would be part of every such command and soon mean nothing. If an owner wants to rule copies out, a field `local_copy: never` in `SpaceConfig` can follow.

**Open questions**

- *Should the owner's `kleya space mount` fall back to a copy as well?* **Recommendation:** no. On an own machine an impossible mount is a surprise, and exit `2` with the name of the option is the better answer.
- *Should agents on a copy take claims themselves?* It needs a command, such as `kleya space claim take`, because a file on the local disk decides nothing. **Recommendation:** a change spec of its own once several agents on such hosts choose their own tasks. Until then the orchestrator claims for them.
- *Should `artifact publish` and `get` work on a copy?* The daemon would read and write the files that `kleya` names. **Recommendation:** add it when an agent on such a host has to hand over build results. Small ones can be committed.
- *Should `quarantine restore` work into a copy?* **Recommendation:** not now. A host with a mount can do it, after the workspace was released.
- *Should a deleted file leave the store although an unstorable file has its inode number?* Today its name stays for as long as such a file exists, because the pass cannot tell it from the deleted one after a rename. On ext4 this is common: the next new file gets the number at once. No content is lost, but another host sees a file that was deleted. The birth time can tell them apart. No rename changes it, and ext4, XFS, Btrfs and an overlay over them have it, so another birth time proves another file. **Recommendation:** note it with the other attributes of a file, and let the name go if both are known and differ. It costs one more field for each file and no further reading of content. If one of them is unknown or both are equal, the name stays as today. The ctime of the deleted file cannot take its place, because a clock that was set back would make a renamed file look new.
- *How long may an attach take before `kleya launch --space` gives up?* Copying a large repository takes minutes. **Recommendation:** no limit as long as bytes arrive, and an interrupt that leaves the daemon copying.
