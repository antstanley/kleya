# 08 — Local Copy on Hosts without a Mount

**Status:** Draft · **Date:** 2026-12-28 · **Owner:** Kleya maintainers · **Scope:** spaces

**Read first:** [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md), [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md#flush) and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).

A Linux host that cannot mount NFSv3 holds a Space as a **local copy**: ordinary files on its disk. `kleya-spaced` keeps the copy and its encrypted local store in step. The store has the same content and the same rules as under a mount, so flushes and leases work from it without a change. Only the way between programs and the store is another one.

A copy is made only on request, with the option `--copy`, which the help does not show. It is for tests so far, because [parts of it are missing](#assumptions-and-open-questions).

```text
  mount:  program ── kernel ── NFSv3 server ──┐
                                              ├── local store ── flush ── bucket, peers
  copy:   program ── files ◀── pass ─────────▶┘
```

---

## Responsibilities

1. Find out whether the host can mount, before a grant is signed.
2. Write the repository and the leased workspaces to the disk, completely or not at all.
3. Bring what programs change into the local store within seconds, and say when it is stored.
4. Bring new commits of other hosts to the disk, and touch no branch and no file that a program uses.
5. Go on after a crash, and take a workspace away from programs once another host has it.
6. Delete the files at the end, except those that are not in the store.

---

## When a copy is used

For `EnrollInfo` the daemon finds out whether this host can mount. The first line that applies decides:

| Test | `mount_support` |
|---|---|
| The bounding set of the daemon (`CapBnd` in `/proc/self/status`) lacks `CAP_SYS_ADMIN`, as on Fargate and in most containers. No program that it starts can mount, `sudo` included | `impossible` |
| The daemon is not root and has `NoNewPrivs: 1`, as a development user on a Lambda MicroVM. It can never become root | `impossible` |
| A trial ends with `Connection refused`. The host got as far as the server | `yes` |
| A trial ends with `Protocol not supported`. The kernel has no NFSv3 client, as on a Lambda MicroVM | `impossible` |
| A trial ends with `Operation not permitted` or `permission denied` from `mount.nfs`, as in a user namespace | `impossible` |
| Anything else: `mount.nfs` or `sudo` missing, a password wanted, no answer in time | `failed`, with the message |

A **trial** is the [mount command](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) of the daemon with `retry=0` in the C locale, for a loopback port on which nothing listens, for at most `COPY_PROBE_TIMEOUT_SECONDS`. The first two lines need no trial, so an image without `nfs-utils` gets a copy too. `yes` and `impossible` are kept for the life of the daemon. After `failed`, the next `EnrollInfo` tries again. macOS answers `yes` without a trial. The keys in the answer are read after the trial, because a grant that ends meanwhile replaces them.

| Command | Can mount | Impossible | Failed |
|---|---|---|---|
| `kleya space mount` | Mount | Exit `2` with the reason, and nothing is signed | The mount says what is wrong |
| `kleya space attach --node` | Mount | The mount fails, and says why | The same |
| Each of them with `--copy --ws <ws>` | Copy | Copy | Copy |

A failed mount never turns into a copy by itself, because a copy gives up encryption on the disk. macOS refuses `--copy`. The daemon goes on running with its answer, so the message of exit `2` names `kleya space daemon stop`, after which a repaired host is tried again.

A Space has one form at a time on a host. To change it, unmount and attach again. The local store is the same for both, so a store that was kept can be resumed in either form, once no files of a copy are left. After a crash, that takes `--copy` once more and then `unmount`.

---

## What is on the disk

The copy has the paths of a mount, by default at `~/space/<name>`:

| Path | In a copy |
|---|---|
| `ws/<ws>/` | Every file of each leased workspace. Writable |
| `repo/.git/` | The whole repository, with `worktrees/<ws>/` of the leased workspaces. Writable, as Git needs it |
| `repo/.jj/`, `ws/<ws>/.jj/` | Not there, see [`jj`](#jj) |
| `shared/`, `artifacts/` | Not there |
| `ws/.quarantine/` | Only what this copy has [lost to another host](#when-another-host-takes-the-workspace) since it began |
| `.kleya/` | Unfinished and ended trees, [files that were kept](#the-end), and `copy-id`, 16 random bytes as hex |

The root has mode `0500`, so no other user but root can read anything. `ws/` and `repo/` have no write permission either (`0555`). Git therefore cannot add a worktree in `ws/` that nobody would store. The daemon gives itself the permission for the moment of a change there. These modes stop mistakes. They do not stop root, or a program of the same user that changes them. `status` names files that have appeared where nothing is stored.

**The record of the copy.** `<state_dir>/<space>/copy.json` ([`LocalCopyRecord`](canonical-types.schema.json)) has the path of the copy, its `copy-id`, and the `boot_id` of the kernel under which it was made. It is written before the first file and removed after the last one. It is not encrypted, so that a daemon without a key can say where files are and `unmount --discard` can delete them. It stays in `<state_dir>` also if [`store_dir`](05-loopback-nfs-and-recovery.md#place-of-the-local-store) has the local store elsewhere, so that it is found while that disk is not there. The daemon reads, changes and deletes files only in a directory whose `copy-id` is the one in the record.

The directory must be empty or be the copy in the record. It must not be inside the local copy of any Space, whose passes would store its files for everybody who reads that Space. For the same reason it must neither contain the place of the local store nor lie in it, and no place of a store may be chosen in a copy. It must not be in `<state_dir>` either, also while the store is elsewhere: a move back to the usual place clears that place first. Nor may it be among the [host files](09-host-files.md) of a Space, which are deleted with it. Links on the paths are resolved first. It must be on ext4, XFS, or an overlay file system that is not mounted `volatile`. Others are refused with `Validation`: on `tmpfs`, on network file systems and with `volatile`, the daemon could miss changes ([Changes without a new time](#changes-without-a-new-time)).

---

## Copying in

**Whole, not on demand.** Without a file system of its own the daemon does not learn that a program opens a file. So everything is copied before a program starts: first `repo/`, then the workspace. The listings give the size of each in advance. If the volume would then have less than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation) left, or if there were more than `COPY_FILES_MAX` files, copying in fails with both numbers, and nothing is written. The limit on files applies only here. A partial or shallow clone would make the repository smaller, but [such a repository cannot be shared](02-namespace-and-vcs.md#contributions). A repository that is too large needs a Node with a larger disk or one that can mount.

**Each tree has a state in the local store.** The trees are `repo/` and each `ws/<ws>/`. The state says where a tree is and what its files mean, also after a crash:

| State | Meaning | After a crash |
|---|---|---|
| `new` | It is being written in `.kleya/new/` | It is deleted and written again, unless it is already at its path. Then the rename was the last step, and it becomes `placed` |
| `placed` | It is at its path, and passes read it | The next pass goes on. If this host does not hold the workspace any more, it becomes `ended` |
| `lost` | It is on its way to `ws/.quarantine/`, or there | Looked for at both paths, then [the takeover](#when-another-host-takes-the-workspace) goes on |
| `ended` | Everything in it that could be stored is in the store. It is being deleted | The deletion goes on |

A tree that is `placed` or `lost` and nowhere on the disk is forgotten with a warning in the log, and copied in anew from the store. If a tree is in two places, the attach fails with `Validation`, names it and changes nothing.

**A missing tree is no deletion.** Passes take over deletions only from a tree that is `placed` or `lost`, and only while `copy-id` is right and the directory of the tree is there. Otherwise a pass fails and changes nothing. So neither an unfinished copy, a half-deleted one nor a lost disk can empty a workspace in the bucket.

**Steps.**

1. Take the lease as for a mount, and load the snapshot into the local store. If the store was kept, its tree with its edits is the source and not the snapshot in the bucket.
2. Write the files to `.kleya/new/`, up to `COPY_FETCHES_MAX` chunks at a time, in the order in which packlets hold them, so that [neighbours share a request](03-sparse-storage-and-s3.md#hydration-and-locality-prefetch-flow). Each chunk is checked as always. It passes through the chunk cache, because only chunks that wait for the cache share a request, and the cache gives it up when the volume needs the space.
3. Set modes and modification times from the store. Links are created as they are. Every path is opened name by name below the root and no link is followed, also when files are read or deleted later.
4. Sync the files (`syncfs`), note in the local store the state of every file as it is on the disk, rename the tree to its path, and note it as `placed`. `syncfs` writes back all that waits for this file system, also from other programs, so this step can take long while they write much.
5. Do steps 2 to 4 for `repo/` first. Passes read it from then on, and Git can use it. Then [take over](02-namespace-and-vcs.md#contributions) what the last holder left with the workspace, which needs Git. Only then follow `worktrees/<ws>/` and `ws/<ws>/`. If this fails before the first workspace is there, the whole copy fails.

`AttachGrant` answers once the lease is held. `kleya` then follows `Status`, shows files and bytes on stderr, and ends when the workspace is there. An interrupt ends only the waiting, with exit `130`. Until then, other commands for the workspace exit `74` and say that it is still being copied in. The files and bytes in `status` are those of the step that runs: of the repository, or of one workspace with its worktree.

**A further workspace** is copied in while programs use the others.

**The worktree comes with its workspace**, also for the first one: `repo/` is copied in without any `worktrees/<ws>/`, and each workspace brings its own just before `ws/<ws>/`. So copying in can stop after any step and go on with another workspace. If the worktree is there already from an earlier try, it stays if it is what the store has. If not, it is written again, unless it has something that the store lacks: then the workspace is refused with `Validation`, and the file is named.

**Branches that come with a workspace** are taken over like on a [mount](02-namespace-and-vcs.md#contributions), with one difference. They are changed on the disk, by Git, after a pass has read what programs have. The next pass brings the result into the store, and only then is the takeover complete. So a crash in between repeats it, and finds the branches that are there already.

- While no worktree is on the disk, no program can have a branch checked out. A branch then moves as on a mount.
- As soon as there is one, branches are only created. One that exists with another value stays where it is, also if only the last holder has moved it. The other value becomes a branch below `space-diverged/`, and `status` names it under `diverged_refs`. The worktree that was copied in has the commit of its last holder checked out, without a branch if it was one of these.
- If Git has a lock, or a program changes a branch meanwhile, it is tried again.
- On a [disk that takes several names for one](#names-that-the-disk-takes-for-one), a branch or tag without room gets the name of a copy, and a remote-tracking ref is left out.

If the takeover fails, for example because the bucket has no answer for a commit, the workspace waits and `status` says why. It is tried again after `COPY_PASS_GAP_MAX_SECONDS`. Other workspaces are copied in meanwhile, and passes and flushes run.

**After a failure or a stop.** A bucket that does not answer is asked again every `COPY_FETCH_RETRY_MS` until the grant ends, and `status` says why the workspace is not there yet. Any other failure, such as a full disk, removes `.kleya/new/`, and a tree that was already renamed but could not be noted as `placed`, gives the lease back as a [failed attach](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) does, and appears in `status`, which names the workspace under `failed`. A workspace whose edits are in a store that was kept is not given back. If nothing of the copy is left, the next attach of a workspace, also with `ws attach`, begins it again at the same path. What a killed daemon has left is seen to at [the next attach](#restarts). No path of a workspace ever shows part of it, and the bucket is unchanged.

Git finds other inode numbers and change times than its index has, so the first `git status` reads every file once. The files keep their modification times, so build tools that compare them work.

---

## Copying back

### Passes

A **pass** compares the disk with the local store and takes over what is different. The next one begins `COPY_PASS_GAP_MIN_SECONDS` after the last has ended, or after `COPY_PASS_GAP_FACTOR` times its length if that is longer, but at most `COPY_PASS_GAP_MAX_SECONDS`. Passes also run when a command or a lease needs one. All these times are taken from the clock that nobody can set.

The daemon does not watch the directory. A pass looks at every file, so there is no event that can be lost, no limit on watches, and no other way of working after a restart. Listing 100,000 files with their attributes takes 0.12 s, and the names of 460,000 Git objects 0.06 s.

A file is read if its inode number, size, mode, modification time or **change time** is another one than the store has noted. Programs can set the modification time and not the change time, so a file that is replaced with its old time is noticed. A pass does not enter directories that [`.spaceignore`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) names, such as `target/` and `node_modules/`. They stay on this disk, are never stored and end with it. `.gitignore` plays no part. Other build directories belong in `.spaceignore`, or they are uploaded.

### From the disk to the store

What a pass finds goes into the store as if a client of the mount had changed it: under the same checks, with the same edit marks and names, and with the state of the file on the disk in the same transaction. A crash therefore never leaves a file that counts as stored although its content is not. A file that is read again and has the same content is no edit, and only its noted state changes. If the store cannot read its own version of a file, the one on the disk replaces it. If the daemon has no file descriptor or memory left for the comparison, nothing is known, so the pass fails and the next one tries again.

The transaction is durable a moment later and not at once, as for a client that has not asked for `fsync`. A power failure can undo the latest ones, content and noted states together, and the next pass finds the changes again. So the store is synced before a file is deleted from the disk because the store has it.

Each copying in of a tree gets a number, and the noted states carry it. So what an earlier copy has noted never counts for a new one, whose directory may be empty, and nothing has to be deleted for that.

The repository on the disk can also name worktrees of workspaces that this host does not hold, and `kleya-space/`, which only the daemon writes. The store keeps its own version of both, `status` names the worktrees as `not-stored-here`, and the rest of the Git state is stored.

The order makes every state in between a safe one:

1. Read the refs, `HEAD` and the files of `worktrees/<ws>/`, among them the index, and keep them in memory. Submodule repositories in `worktrees/<ws>/modules/` can be too large for that and are stored as other files in step 4, or in step 6 if step 5 has to store the directory of the worktree first. If `repo/.git/` or its `HEAD`, `objects/` or `refs/` is not there, the pass fails and changes nothing. `repo/` is read-only, so `rm -rf repo/.git` leaves an empty directory. Loose refs are read before `packed-refs`, as Git does.
2. Store new files in `repo/.git/objects/`. Git writes objects before what names them, so the objects that step 1 needs are there by now. `git gc` can move objects from loose files or old packs into a new pack meanwhile. The pass therefore lists loose objects before packs, and lists the packs again until two listings agree and every file listed could be read.
3. Read again what step 1 has read. If anything is different, begin again at step 1, up to `COPY_READ_ATTEMPTS_MAX` times. Objects that do not keep still in step 2 count as such an attempt too. So does an object that cannot be stored, because a ref could need it. After that the store keeps the Git state of the last pass, and the next pass tries again. A `HEAD` of one branch is therefore not stored with the index of another, and no ref without objects that were deleted meanwhile. A reflog can name an object that Git has made after step 2. The next pass stores it.
4. Store new and changed files of the workspaces, and the rest of `repo/.git/`.
5. Store what step 1 has read, in one transaction. It also removes the names that both readings lack. The directory of a worktree that has submodules in the store goes with them in step 8.
6. List the trees once more if one of these is true, and store what is new in that listing:
   - a command or a lease waits for the pass,
   - a name is gone, or was gone or stood for another file when it was to be read,
   - a file has become a directory, or the reverse,
   - a submodule waits for the directory of its worktree,
   - a name stands for another file than the store has noted, and the noted one is nowhere in the listing, as after `mv a b; touch a`.
7. Read once more what step 1 has read, and compare.
8. Remove the names that both listings lack.

**Renames.** A program can move a file from a directory that has not been listed yet to one that has. One listing then has it nowhere. The second one begins after the first has ended and finds the file at its new path, where it is stored before the old name goes. A file that is moved twice within the two listings can still be missed. The next pass stores it. If a file has become a directory, or the reverse, in both listings, the old and the new one are exchanged in one transaction, and what is below a new directory is stored after that.

**Nothing goes while something waits.** The content of a name that is gone may be on the disk under another one, which the pass has seen and could not store. So names are removed or exchanged only if everything new of the pass is in the store, in every workspace and in the repository, because files move between them. Each step is therefore done for all trees before the next one. A file that is still the one that the store has under its name, such as a log that a program writes, is only out of date there and holds up nothing. `status` names it all the same. Four kinds of files wait for the next pass, and `status` names them as changing:

- A listed file that changed on every reading, or was gone or replaced when it was read. One that the second listing has under some name is judged by that listing.
- A file that has become a directory or the reverse, and what is below it, until both listings agree.
- A submodule whose worktree could not be stored, because the Git state did not keep still.
- A new file in the second listing whose name belonged to a file that the first listing still had and the second has not. That one may have been moved during the second listing, and the store has it only under this name.

A file that can never be stored, such as one over `FILE_BYTES_MAX`, does not hold up the others. Only its own former name stays in the store, which the inode number tells. The same holds for a file that was moved to where nothing is stored, such as `.jj/`. There its size and modification time have to be the same too, because the number of a deleted file soon belongs to a new one, and `jj` makes many. Without that the deleted file would stay in the store and come back on the next host. Git objects are the exception: a new pack has the content of all that `git repack` has deleted for it. If one of them cannot be stored, all objects stay in the store.

Names that `.spaceignore` covers, and that the store has from a mount or from before the pattern was written, leave it only with the directory that led to them.

**No flush reads half a pass.** No flush [begins to read the store](03-sparse-storage-and-s3.md#flush) during a pass, or after one that was cut short until another has ended. A flush that has begun does not hold up a pass, and neither do heartbeats.

**Files that change while they are read.** The daemon looks at a file before and after it has read it, and reads again if it is another one, up to `COPY_READ_ATTEMPTS_MAX` times. Then the store keeps its last version and the next pass tries again. A file that has not kept still for `COPY_UNSTEADY_SECONDS`, such as a log, is stored as it was read, and `status` names it. It can then mix two moments, which a flush of a mount never does. A file is not read again before `COPY_PASS_GAP_FACTOR` times the length of its last reading has passed, unless a command waits for it or it belongs to the Git state, all of which would have to wait with it. For several files that belong together, such as a database and its log, the rule for mounts holds: only programs that survive a power failure can rely on them.

**What cannot be stored.** Of hard links, each name becomes a file of its own. `status` names everything else that stays out, with the reason:

| Found in a workspace | `ws flush` and a plain end |
|---|---|
| A socket, a pipe or a device. It has no content | Succeed and name it on stderr |
| `.jj/` that a program has made here, a name that is not UTF-8, a submodule whose name ends in `.lock`, a file over `FILE_BYTES_MAX`, a path with more than 128 names, which a mount refuses too, a file or directory that the daemon's user cannot read, another file system that is mounted there | Exit `74` and name it, because content would be lost |

**A full disk.** The copy and the local store share a volume unless `store_dir` names another one, and programs do not see the store's reserve. If the store finds no room, it gives up cached chunks and the extents of flushed files [as under a mount](03-sparse-storage-and-s3.md#flushed-files-and-their-extents). If that is not enough, the pass ends, `status` shows the copy as `failing`, and the edits stay in their files until a later pass has room. Nothing is deleted from the store or the disk. An edit needs its size a second time until it is flushed, so a workspace should not fill more than half of what is free after copying in.

### Changes without a new time

A program that writes through a shared memory mapping changes the time of a file only when it first touches a page. Later writes to the page change nothing that `stat` shows, until the kernel has written the page to the disk. A daemon that relied on times alone would miss them for good.

So a file that was read is **unsettled**, and every pass that a command or a lease waits for reads it once more, whatever its times say. In the background, at most every `COPY_SETTLE_SECONDS`, the daemon settles files in this order:

1. Note the change time of each unsettled file.
2. Write a file in `.kleya/` until its change time differs from all of these.
3. Have the kernel write the file system back (`syncfs`).
4. Read the files. One that still has the change time of step 1 is settled.

Each write to a settled file changes its time: the write-back has made its pages read-only, and the clock of the file system has moved on. The order matters. A page that is written after step 3 and before step 4 is open for further writes that nobody sees, but the file then has a new time and stays unsettled. Step 2 does the same for two writes within one tick of the clock.

### Git

**The daemon never moves a branch that a program can have checked out.** It writes to the repository of the copy only new objects, `refs/remotes/space/`, `refs/remotes/space-shared/`, `kleya-space/allowed_signers`, and the branches that [come with a workspace](#copying-in). Everything else in `repo/.git/` goes from the disk to the store.

- **What others contribute** comes to the store as on a mount, and then to the disk: first the checked objects, then the refs. An object is written below `.kleya/new/` and gets its name with one rename, a pack before its index. It gets the time of that moment, so that `git gc` does not delete it as an old one before the refs are there. Objects wait while a workspace is being copied in. Git can delete a directory of `objects/` meanwhile, because it has packed all that was in it. The store keeps such a directory if an object waits in it, and the daemon makes it again.
- **The daemon's refs** are changed by `git update-ref --stdin`, under Git's own locks: one transaction deletes, and a second one writes, because `a` can only take the place of `a/b` once that is gone. If Git has a lock, the change waits for the next look. The store has the right values, so the refs on the disk are compared with it each time the host looks for changes of others, at least every `SHARED_POLL_SECONDS`. That undoes what programs have changed there. A ref for which [the disk has no room](#names-that-the-disk-takes-for-one) beside the others is not written. Neither such a change nor one of `kleya-space/` is ever taken over. A file or link in the place of one of these directories is deleted, because Git would follow the link out of the copy. If `refs/` or `refs/remotes/` itself is a link or a file, it stays, no ref of others is written, and `status` says why. `git verify-commit` on such a host proves as little as the file it reads. `kleya space verify-commit` does not use it.
- **A commit that was deleted here**, by `git gc --prune=now` before a ref led to it, is noticed when its ref is to be written. The ref waits, and the contribution is applied again from the bucket.
- **Every branch counts as checked out** when a [shared slice](02-namespace-and-vcs.md#shared-slices) is applied. If a shared branch moves, its value appears at `refs/remotes/space-shared/<branch>`, and the local branch stays where it is, like one beside its `origin`. An agent merges it or rebases onto it. A new shared branch appears there only. Shared tags are not created.
- **Config** gets its [managed settings](02-namespace-and-vcs.md#git-git-worktree-mechanics) and the shared keys before it is copied in. The daemon waits for the shared data for at most `SHARED_FIRST_TIMEOUT` (10 s), and goes on without it. After that only programs change the file. Shared keys that others change come with the next copying in.
- **Deleted objects**, for example after `git gc`, leave the store under the rule for two listings, and only if step 5 has stored the refs of the same pass and step 7 finds them unchanged. Otherwise a branch that is deleted after step 3 would stay in the store without the objects that `git gc` has removed with it.
- **Host-local data** goes to the store too, as on a mount: hooks, reflogs, `config.worktree` and submodule repositories. So a stash, with all its older entries, keeps the local store at the end and is named under `local_only`. Lock files, unfinished files of Git and commit-graphs are not read. A submodule whose name ends in `.lock` cannot be told from a lock by its path. It is not stored, and `status` names it as `unsupported-name`.

Commits are signed as on a mount, because `kleya space sign-commit` talks to the daemon and not to the disk.

### `jj`

A copy is for Git. `repo/.jj/` and `ws/<ws>/.jj/` stay in the store as they are, are not written to the disk, and do not count as deleted. A workspace that has a Git worktree beside its `.jj/`, as `jj workspace add --colocate` makes it, can be used with Git alone. A host with a mount goes on with `jj`, whose first command takes over the commits and files that Git has made. A workspace with `.jj/` and without a Git worktree is refused with `Validation`, which says so. A new, empty workspace is not: `git worktree add` can fill it.

The daemon never asks `jj` about a copy, so it cannot tell which of two operations is newer. If a workspace comes with operations that this host lacks, both stay in the store as concurrent ones, up to `JJ_HEADS_MAX` (16), and the next command of `jj` on a host with a mount merges them. With more, those of the last holder are not used, and `status` says so.

If a program makes a `.jj/` in a copy all the same, it gets the [managed setting](02-namespace-and-vcs.md#jujutsu-jj-workspace-mechanics), because refs of other hosts come and go there too.

---

## What `ws flush` promises

`kleya space ws flush` runs a pass that begins after the command and reads every unsettled file again, and then flushes. If it exits `0`, **everything that programs had written to the workspace, its index and the repository before the command was started is in the bucket and confirmed**, with four exceptions:

- ignored files,
- [attribute files of macOS](02-namespace-and-vcs.md#directory-layout-and-slice-routing), such as those from an archive, which are never stored,
- what this host [does not contribute](02-namespace-and-vcs.md#contributions), such as stashes and notes, which `status` lists under `local_only`,
- sockets, pipes and devices, which stderr names.

"Written" means that the call of the program has returned. What a program still holds in its own buffers is not written.

It exits `74` and names the reason if a file with content could not be stored or did not keep still, if the Git state did not keep still, if the disk is full, if the pass takes longer than `COPY_FLUSH_PASS_TIMEOUT_SECONDS`, and if no pass reads the workspace, because the copy ends or has ended. All other files are flushed all the same. If another host has taken the workspace, it exits `75` as on a mount. A program that still runs can write after the pass, so whoever needs a state that fits together stops the program first.

## How much can be lost

A MicroVM or task that ends without a word takes its disk with it. Then everything is lost that no confirmed flush has:

| Part | Time |
|---|---|
| Until a pass has seen the change | About 2 s, up to 30 s if a pass takes 3 s or more, and the length of the pass. For writes through a mapping, up to `COPY_SETTLE_SECONDS` more |
| Until the flush begins | At most 10 s after the last flush in a workspace that comes to rest, up to 30 s in one that never does, and more on a slow connection, [as on a mount](03-sparse-storage-and-s3.md#flush) |
| The flush itself | Usually a few seconds. A large new file takes as long as its upload |

A copy adds the first row to what a mount loses. Commits are no exception. The dead host goes on to hold the lease, and the next one needs `--takeover`.

- **A daemon that has crashed** stores nothing until the Space is [attached again](#restarts), and programs do not notice. On a mount they would stop.
- **A stop signal.** After `SIGTERM` the daemon runs the last passes, for at most `COPY_LAST_PASS_TIMEOUT_SECONDS` together, then flushes and releases, as in [every teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry). It deletes the files that the store has. Others stay in `.kleya/ended/`.

---

## What a mount enforces and a copy does not

| On a mount | On a copy | What a program sees |
|---|---|---|
| A workspace that another host has taken is read-only at once | It is moved away, see [below](#when-another-host-takes-the-workspace) | `kleya space exec` stops it with exit `75`. Any other program finds that `ws/<ws>` does not exist any more |
| A `strict` workspace is read-only while its lease cannot be checked | Nothing stops a write. `exec` stops its program. Passes go on into the local store, and no flush runs until the lease is checked. If it was taken, the edits go to quarantine | `exec`: exit `75`. Others: nothing |
| Workspaces of other hosts are read-only | They are not there | `ENOENT` |
| `shared/` has what the hosts share | It is not there | `ENOENT` |
| A claim in `shared/claims/` succeeds on one host only | Claims cannot be made or seen | `ENOENT` |
| An artifact is published by a rename and then cannot change | Artifacts can only be [listed](06-ipc-and-daemon.md#local-copies) | `ENOENT` for `artifacts/` |
| `allowed_signers` cannot be changed | A program can change it on the disk | See [Git](#git) |
| When the grant ends, no content can be read | The daemon takes over the last edits and [deletes the files](#the-end). A program that runs can read them until then | `ENOENT` |
| Only the owner's user can read, and root cannot | Only the owner's user and root | |
| Setuid and setgid bits are dropped, owners cannot be changed | Dropped when a file is stored; the disk keeps them | |
| Ignored files stay in a store that is kept, encrypted | They are deleted at every end, with files such as `.env.local` | |
| A full disk or another error appears in the program that wrote | `status` and `ws flush` report it | Nothing |
| Locks (`flock`, `fcntl`) work among programs of the host | The same, by the local file system | |

A grant for a copy is always limited to workspaces. `--shared-write` is refused, and so is a new grant that is not limited, while the last one goes on. With it, a mistake about a file that is missing on the disk would delete it for every host, and merging Nodes [can mount](02-namespace-and-vcs.md#merging-nodes).

### When another host takes the workspace

The fence cannot reach into programs, so it takes the directory away from them:

1. `ws-lease` answers `fenced`, and `kleya space exec` begins to stop its program. A workspace that is still being copied in is not copied in any further.
2. Note the tree as `lost`, and rename `ws/<ws>/` to `ws/.quarantine/<ws>@epoch-<E>/`, with the epoch of the lease that this host had. New opens by the old path fail from now on. Programs that are in the directory or have files open go on there. The Git link in it leads nowhere any more, so they cannot commit from it.
3. Run a pass over the renamed tree and the repository that reads unsettled files again. This takes the place of the kernel's [write-back](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters). Git commands in other workspaces of the copy can disturb the Git state, so the pass is repeated up to 3 times until it keeps still. After that the takeover goes on with what the store has.
4. Make the workspace read-only in the store and go on as on a mount: upload, store the `QuarantineRecord`, and give the workspace up. Then delete `worktrees/<ws>/` from the disk, or set aside what of it the store does not have.

If step 3 fails, the edits stay in the directory and the next heartbeat goes on there. What a program writes after step 3 is only in that directory. `status` names files that differ from what was stored, and [the end](#the-end) keeps them. A workspace without edits is noted as `ended` and deleted under the same rule, before the store shows the tree of the new holder: what is noted of the old files would be gone after that. The tree of the new holder is not shown on the disk.

Attaching the workspace again, also if another host still has it and the attach is refused, first ends the directory in quarantine as [above](#the-end), and then copies the workspace in anew. So does `quarantine delete`.

`kleya space quarantine list` and `delete` work. `restore` into a workspace that is a copy is refused with exit `2`: it would have to put files in the place of those that a program may be writing. It runs on a host with a mount.

---

## Plaintext on the disk

Under a mount, the disk has only ciphertext, and its key exists only in memory. **A copy is plaintext:** the files of the workspace and the whole history in `repo/`. Whoever can read the disk can read them: root, a backup or image of the disk, and the provider of the machine. If the platform encrypts the disk, the provider's service still opens it, also with a key that the customer manages. A daemon that is killed leaves the files there until the next attach. Deleting frees the blocks and does not overwrite them. The bucket, the network and the local store are encrypted as before, and synced credentials stay in memory.

The operator is told at each attach, on stderr:

```text
space 'work': copied to /home/ec2-user/space/work, 2.1 GiB in 48,210 files
files there are not encrypted; root and whoever has the disk can read them until the Space is unmounted
```

### The end

`kleya space unmount`, `ws release`, the end of a grant and a stop signal end a copy, or one workspace of it. On a copy, these steps take the place of steps 1 and 2 of [every teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry):

1. Run a pass and flush. If the pass could not store a file with content, or the Git state, `unmount` and `ws release` without `--force`, `--offline` or `--discard` exit `74` with its name, and nothing has changed. `unmount --offline` and the end of a grant do not flush.
2. Run a second pass. If it finds an edit, a program is still writing. `unmount` and `ws release` without `--force`, `--offline` or `--discard` then exit `74` like for a busy mountpoint and name the file, and nothing has changed. In all other cases the edit is in the store now, and is flushed if there is a grant. No other pass begins after this one, also not for a `ws flush`, which then exits `74`: an edit that is stored after the last flush of its workspace would be released as if it were in the bucket. What a program writes from then on differs from what the store has noted, and stays. If the end fails before step 4, passes go on.
3. Release the workspaces, or keep the [local store](05-loopback-nfs-and-recovery.md#retained-local-store), as for a mount. If this fails, the copy stays as it is.
4. Note the trees as `ended` and rename them to `.kleya/ended/`, so that no new program finds them. No pass reads them any more.
5. Delete each file whose state is the one that the store has noted. An [unsettled](#changes-without-a-new-time) file can have changed without a new time, so it is compared with the store first. A program can replace a file in the very moment of its deletion. So each file first gets a name in `.kleya/` that no program knows, and is looked at again there. If it is not the one that was looked at before, it goes back to its path. If its path has yet another file by then, it becomes `.kleya/ended/kept-<n>`, and both stay. What a program puts at the path from then on is a file of its own and stays as well. A directory whose mode shuts out its owner is opened for that. Then delete what passes skip (ignored directories, sockets, and lock and unfinished files of Git), and `copy.json` last. This includes `ws/.quarantine/`. When one workspace of several ends, only its tree and `worktrees/<ws>/` go.

**A file that differs is not deleted.** If the passes could not take over a file, or a program has changed one since, it stays with its path in `.kleya/ended/`. The command says so and exits `74`, `status` names it, and `copy.json` and the local store stay, with `flushed` false. So `kleya terminate` asks before it ends the Node. Only a write to a file that is still open, after the last look at it, is lost, as it would be after any deletion. The user copies such files out and ends the copy with `unmount --discard`, which deletes everything, also without a grant.

**Kept files do not stand in the way.** After a `ws release` the rest of the copy goes on, and after the end of a grant the next one can go on with the copy. If the workspace is attached here again while files of it are kept, what is left of its tree becomes `.kleya/ended/kept-<n>/`, and the workspace is copied in beside it. `status` goes on to name these files. A directory in which nothing is left is deleted. There are at most `COPY_KEPT_ASIDE_MAX` such names; after that the attach fails and names the file.

With `--offline`, or when a grant ends, the edits are in the encrypted store and the plaintext is gone. The next attach copies the workspace in from that store. After a pause of the lease, the last passes of a grant take over edits all the same, because they change only the local store.

---

## Restarts

A daemon that has crashed leaves the files and its store. Programs go on, and nothing is brought back until the Space is attached again. `status` shows the copy as `left`, also without a key and without a daemon. As the grant is only in memory, the operator has to attach again, as with a mount: with `--copy` and the same path, for any workspace that the grant allows. An attach without `--copy` is refused with `Validation` and names the directory.

The daemon then goes on from the [state of each tree](#copying-in), runs a pass before anything else, and [resumes the store](05-loopback-nfs-and-recovery.md#retained-local-store). No flush begins before that pass has ended. Edits made without a daemon are therefore edits like any other, as long as the host has not been restarted. If another host has taken the workspace meanwhile, they go to quarantine, also if the attach is then refused because that host holds it. A grant that does not allow a workspace which this host still holds is refused, and the last one goes on. Until the files that are left were read, no workspace of the copy is given up to another host that has taken it: each heartbeat tries again. The daemon also closes the directories around the trees, which an earlier one may have left open.

**A copy belongs to the boot in which it was made.** After a power failure the disk can have an older version of a file than the store: the store was synced, and the pages of the file were not. Nothing on the disk tells an older file from a newer one, because even its times can be older or newer than its content. A pass would take the older file for an edit, and replace the newer content in the store and then in the bucket. So the daemon compares the `boot_id` in the record with `/proc/sys/kernel/random/boot_id`. If they differ, **no pass ever reads these trees again**, whatever ended the last boot:

1. Note each tree as `ended`, and rename it to `.kleya/ended/`.
2. Delete each file that is as the store has noted it. The store has this version or a newer one.
3. Keep every other file in `.kleya/ended/kept-<n>/`, and name it in `status` as `kept`. It is an edit that no pass had seen, or an older version. The user decides, and nothing is lost either way.
4. Write the new `boot_id` to the record, and copy the trees in anew from the store, with all edits that it has. The `copy-id` stays.

**Without a grant**, `kleya space unmount --discard` deletes the files of a copy that was left, and with them the local store and the edits that only it has. The user copies out first what is needed. `unmount --force` and `--offline` leave the files for the next attach, exit `0` and say on stderr where they are.

If the directory of a copy is gone, or nothing but its own empty directories is left, the copy is forgotten with a warning, and copied in anew from the store. That is no deletion. A `copy.json` without a store is what somebody has left who deleted the store by hand. Nothing says which files are stored, so the attach fails with `Validation` and names the directory. `unmount --discard` deletes it. The reverse is refused too, with a mount and with a copy: a store that notes the files of a copy which no `copy.json` names. Nothing would keep what it notes in step with the files.

**The store of a copy.** While the Space is a copy, [`store move`](05-loopback-nfs-and-recovery.md#moving-the-local-store) is refused as for a mount, and names the commands that end the copy, move the store and make the copy again. The same holds after the end of a grant that has left files, while the daemon still has the store open. A `store_dir` that has been changed does not keep `mount --copy` from renewing the grant, because the end of the grant would leave the files to themselves. That includes a copy that the daemon still reads after a restart, or could not read. Files that are `left` do not stop a move once no daemon has the store open: it changes neither them nor their record, and the store has the noted states with it, so the next attach goes on from the new place. If the [place of the store](05-loopback-nfs-and-recovery.md#place-of-the-local-store) is missing, for example because its disk is not connected, the attach fails and names it, and the files and their record stay as they are.

---

## Names that the disk takes for one

A mount tells all names apart. A disk may not: XFS that was made with `-n version=ci` ignores the case of ASCII letters, and ext4 ignores case and Unicode form in a directory with the attribute `casefold`. The daemon does not go by the system or the kind of the file system. It creates two files in `.kleya/` for a moment, once for each copy that it has in use, and looks for them under another spelling.

Git keeps each ref as a file. On such a disk it refuses `refs/heads/foo` beside `refs/heads/Foo`, and all other changes of the same transaction with it. If `foo` is only in `packed-refs`, a new `Foo` would hide it without an error, and `Foo/bar` would become `foo/bar` in a directory of that name. So a ref has **no room** if the disk has another spelling of its name, or of a directory above it. That includes the directories of the daemon, such as `refs/remotes/space/`. Letters are compared by a rule that takes more names for one than a disk does, and never fewer: without case, `ß` is `ss`, and without form, `ﬁ` is `fi`.

| Ref without room | What happens |
|---|---|
| Branch or tag that comes with a workspace | It gets the name of a copy, like one that has [diverged](02-namespace-and-vcs.md#contributions), and `status` names it under `diverged_refs`. If a directory of that name has no room either, the copy has `-` in place of each `/` |
| Remote-tracking ref that comes with a workspace | It is left out, and the log of the daemon names it. The remote still has it |
| Ref that shows the work of another host | It is not written until there is room. The first in the order of their names is, and `space/<ws>/head` before any branch. The store has all of them |

**The refs keep their names for the others.** A ref that came with a workspace and has no room is contributed under its own name. Otherwise the next holder of the workspace would take it for deleted, and so would `jj`, whose operations name it. The host notes in its store, for each workspace, which refs these are, in the transaction that takes the workspace over.

- A copy stands for its branch or tag. Whoever commits to it moves the branch for the next holder, and whoever deletes it deletes the branch there. Tags are never deleted by a move. The copy itself is not contributed.
- A remote-tracking ref that is left out goes on at the commit that it had, as long as this host has that commit.
- If the last holder has moved or deleted the branch when the workspace comes back, the old copy goes, unless a worktree is on the disk already.
- If this host has made a ref of that name itself since, or one that Git cannot keep beside it, the copy is contributed under the name that it has here.

This holds for refs only. If the store has two files in one workspace whose names the disk takes for one, or two such branches from a time when the Space was mounted, copying in fails and names the file.

---

## Assumptions and open questions

**Assumptions**

- The trial tells the hosts apart. Measured on 2026-12-26 with `nfs-utils` of Amazon Linux 2023: a kernel that can mount answers `Connection refused` after 1.1 s. Without `CAP_SYS_ADMIN` in the bounding set, the answer is `Operation not permitted`, also for root. With `NoNewPrivs`, `sudo` refuses. For NFS version 2, which this kernel lacks, it is `Protocol not supported`, the message that a MicroVM gives for version 3.
- The order for settling files misses nothing. Measured on 2026-12-26 with Linux 6.18: after it, each of 20 later writes through a mapping changed the time, on ext4, on XFS and on an overlay over XFS. If a program wrote between the write-back and the second reading, a rule without step 1 missed all 30 later writes. On `tmpfs` all stayed unnoticed, and on an overlay with `volatile` some.
- Whether the upper layer of an overlay is on `tmpfs` cannot be seen from inside a container. Fargate keeps it on the disk of the task.
- Two listings are enough for renames. Measured on 2026-12-26: while a program moved 400 files one after the other between two directories, 3,541 passes with one listing ended without one of the files, and none with two.
- `git switch` does not survive a foreign `HEAD.lock`. Measured with Git 2.50: it changes the files and the index first, then fails on the lock and leaves `HEAD` on the old branch.
- The times for listings were measured on one machine with 16 processors, with everything in memory. A small task is slower, and the gap between passes follows from that.
- `jj` 0.48 goes on in a colocated workspace in which Git alone has committed and edited meanwhile: it moved to the new `HEAD` and showed the edit.
- The clock of the host does not matter. Times of files are compared only for equality. After the clock was set back, a later write could get exactly the noted time again only by an accident of nanoseconds.

- `git pack-refs` can lose a ref that somebody changes twice at the same time. It lists a ref first and deletes its file later if that still has the same value. With Git 2.50, a ref that the daemon deleted and soon wrote again with the value from before was missing once, after 214 rounds of a test. With values that did not come again soon, none was missing in 1,000 rounds. The next look brings such a ref of the daemon back.

**Decisions**

- *Another way into the same store.* **The files are a second front of the local store.** Everything that is hard about Spaces stays in one place and has its tests. Uploading straight from the disk would save the detour, but needs a second flush, fence and recovery.
- *Look, do not watch.* **Compare the whole tree every few seconds.** `inotify` has a limit on watches that a container cannot raise, drops events when its queue is full, says nothing about mapped writes, and misses files in directories that are created quickly. A full comparison is needed to repair all of that, and is cheap enough to be the only way.
- *Everything is copied.* **No files on demand and no partial clones.** An agent reads most of a source tree within its first commands, and Git itself needs a complete repository to be shared.
- *Branches belong to the programs.* **The daemon moves none once a worktree is there, and shows other values beside them.** Moving a branch safely would mean to hold `HEAD.lock` in every worktree, which breaks a `git switch` halfway. The cost is that a local `main` does not follow the shared one by itself.
- *Names that are one on the disk.* **A copy name, by a rule that is known before Git runs.** Git reports only the first ref that it refuses, and hides some without a report, so its answer is no help. Keeping such refs in `packed-refs` alone does not work: Git writes each later change to a file.
- *The repository comes first.* **It is copied in alone, and what the last holder left is taken over on the disk.** Doing that in the store before would be one way less, but only for the first workspace: for a further one, programs already use the repository. Git also needs a repository to answer which commit contains which.
- *A deletion needs proof.* **Two listings, a placed tree and the right `copy-id`.** The absence of a file is the one change that a scan can see by mistake, and the one that destroys work.
- *Never delete what is not stored.* **Leave the file and fail.** A copy exists because of what programs write there, so the end is where a silent loss would hurt most.
- *Deleted out of reach.* **A file leaves its path before the last look at it.** Stopping the programs first would need to know them all. Files that are only renamed would stay as plaintext until somebody else deletes them.
- *Take the directory away.* **Rename a lost workspace instead of making it read-only.** Modes do not stop files that are open, and changing them on 100,000 files takes time in which programs go on. A path that is gone cannot be mistaken for a workspace that is held.
- *One boot.* **After a restart of the host the store is the source, and never the disk.** Syncing the file system before each transaction would keep the disk at least as new as the store, but makes every pass wait for all writers of the volume, and one file that is synced too late is enough to lose an edit. A rule for each file would need an order between the two versions, which nothing gives. The cost is small: a Fargate task and a MicroVM never see their disk again after a restart, and on other hosts the few edits that no pass had seen are kept beside the new copy.
- *Refuse to end under a writer.* **A second pass takes the place of a busy mountpoint.** Moving the trees away before the flush, and back if it fails, would leave more states after a crash.
- *Git only.* **`jj` waits.** Operation heads would have to be merged in both directions while `jj` runs. Agents with Git worktrees do not need that.

**Open questions**

- Several parts of the design are in the change spec [Use a Space on a host that cannot mount it](../../changes/2026-12-26-space_without_mount.md) and not built. Until they are, a copy is for tests:
  - `shared/`, a copy without `--copy` where a mount is impossible, and `exec` that waits for its workspace and warns when the daemon does not answer.
