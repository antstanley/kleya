# Change: Keep macOS attribute files local and make checkouts on a mount faster

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces

Files named `._<name>`, in which macOS keeps extended attributes on an NFS mount, will stay on the host that made them, will no longer appear in `kleya space status`, and will no longer be synced to the disk before the reply. Git will check out with 16 parallel workers in every Space. Together this removes most of the time that a checkout on the macOS mount takes now.

---

## Motivation

**Attribute files appear everywhere.** macOS adds the attribute `com.apple.provenance` to files that many programs create. NFSv3 has no attributes, so the kernel writes a second file `._<name>` of 4,096 bytes beside each of them. In the Space that Kleya is developed in, `repo/.git/refs/heads/` has `._main` beside `main`, 23 of 48 files in `repo/.git/objects/` are such files, and `kleya space status` lists `refs/heads/._main` under `local_only` as if something of the user were unpublished. `kleya space ws release` warns about 30 of them, among which a real warning is lost. The present design stores them like any other file. In a workspace, in `shared/` and in `artifacts/` they therefore reach the bucket and every other host, where they mean nothing. All of those that were looked at held `com.apple.provenance` and nothing else.

**A checkout is slow.** `git worktree add` of 703 files took 22 to 25 seconds. This was measured on a Mac with an internal SSD, macOS 27.2 and Git 2.56.1:

| What | Time |
|---|---|
| Create 100 files of 4 KiB, one after another, on the mount | 30.5 ms for each file |
| The same with attribute files made impossible | 12.4 ms for each file |
| The same on the local disk | 0.1 ms for each file |
| The same on the mount with 4, 8 and 16 at a time | 19.9, 19.5 and 17.1 ms for each file |
| `git worktree add` of 703 files with 1, 8 and 16 workers | 22.5, 11.1 and 7.9 s |
| One `fsync`, `F_BARRIERFSYNC` and `F_FULLFSYNC` on the local disk | 0.03, 0.28 and 2.9 ms |

There are three causes, and they multiply:

1. **Every file is made twice.** For 100 files the client sent 201 `CREATE`, 201 `WRITE`, 201 `COMMIT` and 201 `SETATTR` calls (`nfsstat -c`). About 60 % of the time goes to the attribute files.
2. **Three calls for each file wait for a sync.** `CREATE`, `SETATTR` and `COMMIT` are answered when their change is on the disk (`crates/space-nfs/src/stability.rs`), and on macOS that takes an `F_FULLFSYNC`.
3. **Git sends one call after another.** Its default is one worker, so no two calls share a sync.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Attribute files are host-local; one more managed Git setting |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Exception from stable storage, `nordirplus` on macOS |

No type changes. User documentation: [`docs/spaces.md`](../../docs/spaces.md) (extended attributes on macOS) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (`cp -R` into a Space).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Modify)

Current text:

> **Extended attributes of macOS.** NFSv3 has none, so the macOS client keeps those of `<name>` in a file `._<name>` beside it, and renames and removes that with the file. For the server it is a file like any other. In a workspace it is stored and moves with it, so the attributes do too. In `artifacts/` it is published when it is renamed with its file. In `shared/` hosts with an unlimited grant share it like every other file, and if it and its file both get a conflict copy, the names of the copies belong together as well. In `repo/` it stays on the host, except in the directory of a worktree. Git and `jj` do not add it by themselves because of `info/exclude`, which stays on each host.

Becomes:

> **Extended attributes of macOS.** NFSv3 has none, so the macOS client keeps those of `<name>` in a file `._<name>` beside it, and renames and removes that with the file. The server serves such an **attribute file** like any other, but it stays on its host, in every slice and on every operating system. An attribute file is a regular file whose name begins with `._` and is longer than that, and whose content begins with the four bytes `00 05 16 07`, with which every file of this format (AppleDouble) begins. A file of such a name with other content, an empty one, a directory and a symbolic link are like any other, and so is a file whose content cannot be read. That is no error of the call that asks, so a damaged file can still be removed or replaced. The only files of a user's own that can stay here are therefore AppleDouble files, for example from an archive. The rule comes before `.spaceignore`, which cannot lift it.
>
> - It is in no snapshot, contribution, shared root, artifact or quarantine record, so it does not reach the bucket or another host.
> - It does not count as an edit: `Status` never names it, and it neither makes a workspace `pending` nor keeps a local store from being dropped. A change that turns it into something else, or something else into it, is an edit. macOS creates the file empty and writes to it afterwards, so a new one counts as an edit too, and the next flush finds nothing to store.
> - What reads refs, `jj` operation heads, objects or claims on this host passes it over.
> - Git and `jj` take every file in their directories for one of their own. A listing of a directory in `repo/`, and of any directory `.git` or `.jj` elsewhere and what is below it, therefore leaves attribute files out, and `RMDIR3` there removes them with a directory that has nothing else, as does a `RENAME3` that replaces such a directory. `LOOKUP3` finds them. Everywhere else listings show them, so that a directory that is not empty does not seem to be. A [local copy](../spaces/specs/08-local-copy.md) has no listing that could leave them out. So the attribute files that a mount would hide stay in the store and are not written to the disk, and one that is there goes with its directory.
> - In `shared/` the host decides about their names alone, also while the bucket cannot be reached, and so it does about the creation of every file with such a name, which is empty at first. An attribute file gives way to whatever the shared root has at its path, and does not keep a directory that all other hosts have removed. Such a name is no lock between hosts, because each host creates the file by itself. In `artifacts/` it is never published, so it can be changed at any time.
> - A conflict copy of `<name>` gets none. If the daemon itself renames or removes `<name>`, its attribute file stays where it is.
> - One that a snapshot of another host contains, because an earlier version or a tampered host stored it, is shown like any file. The next flush leaves it out, and reads its content for that if this host does not have it yet. If the content cannot be read, the file is stored on as a file of the user. In `shared/` and `artifacts/` the next publication takes it out of the shared root. A host with an earlier version then deletes its own copy like any file that another host has removed. A host that may not publish keeps such a file as it is, and `Status` does not name it.
> - It is deleted with the tree that it is in, and with the local store, for example when the Space is unmounted. When a workspace is replaced by the tree of another host, its attribute files are deleted.
>
> Attributes such as Finder tags therefore do not move with a workspace. Git and `jj` do not add attribute files by themselves because of `info/exclude`, which stays on each host.

The rest of the paragraph stays.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Git (`git worktree`) mechanics (Modify)

Current text:

> When Git worktrees are enabled on a Space (`--vcs git` or `--vcs both`), `kleya-spaced` enforces four invariants on `repo/.git/`:

"four invariants" becomes "five invariants", and the list gets a fifth:

> 5. **Parallel checkout.** `repo/.git/config` has `checkout.workers = 16`. Each new file waits for a sync of the local store, and calls that wait at the same time share one. Git uses the workers from `checkout.thresholdForParallelism` files on, 100 by default, which is not managed.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Git (`git worktree`) mechanics (Modify)

In the paragraph **Managed settings**, current text:

> each `kleya-spaced` keeps the five settings of invariants 1 and 3 in its own

Becomes:

> each `kleya-spaced` keeps the six settings of invariants 1, 3 and 5 in its own

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Modify)

In the entry **Stable storage**, after the sentence that ends with "are answered once their change and all changes before it are synced, so that neither can take them.", add:

> The exception is a call that changes only an [attribute file of macOS](../spaces/specs/02-namespace-and-vcs.md): it is answered as soon as other requests can see it, also `COMMIT3` and `FILE_SYNC` writes, and the next round makes it durable. A call that gives the file other content than that of an attribute file, or takes such content away, is not such a call, and its sync covers the creation of the name before it. The creation, change or removal of an empty file with such a name is treated the same, because every attribute file is empty at first, but its `COMMIT3` is not. A power failure can therefore take attributes that were set shortly before and an empty file with such a name for which no `COMMIT3` was answered, but no file or name of anything else. `RENAME3` is an exception only if neither its source nor the target that it replaces is another kind of file, and a file with several names only if each is that of an attribute file.

In the entry **Directory cookies**, add at the end:

> A listing of a directory of a repository leaves [attribute files of macOS](../spaces/specs/02-namespace-and-vcs.md) out.

---

## Implementation notes

Two independent pull requests, and a measurement that decides about a third:

1. **Workers.** Add `("checkout", "workers", "16")` to `MANAGED_GIT_CONFIG` in `crates/space-core/src/vcs.rs`, and to the tests that list the settings. Hosts correct their config at the next mount.
2. **Attribute files.**
   - `is_attribute_file(name, head)` in `space-core` takes the name and the first four bytes. `route_path` in `slices.rs` knows only the path, so the check is not there but in the flush, which has the content, and in every place that lists files of `repo/`, `artifacts/` and `shared/`.
   - Conflict copies need no rule of their own: the merges do not see attribute files.
   - `SpaceVfs` reads the first bytes of the file before and after each change under such a name, and tells `stability.rs` what the call has touched. The marks for edits need the same answer, so the file has no flag that a restart would lose, and the exception holds after a restart as well.
   - If a change cannot be judged, because the content is not on this host, it counts as one of a file of the user, with the full promise.
3. **Barrier syncs**, only if the [measurement](#measurement) supports them.

Tests:

- `is_attribute_file` for `._x`, `._`, `..x` and `x`, each with 0, 3, 4 and 5 bytes, with and without the magic. An empty file is none. A flush in every slice of `._x`, `a/._x/b`, a directory `._x/` and a symbolic link `._x`, with a `.spaceignore` that has `!._*`: a `._x` with other content reaches the second host.
- Stability: a `._x` without the magic survives a simulated power failure once its `COMMIT3` is answered, and so does its name. The same for a file with other content that is renamed to `._x`, and for one whose first write is not at offset 0.
- `crates/space-daemon/tests/collection/shared.rs` and `shared_work/`: a host with `._main` beside `main`, `._<id>` in `op_heads/heads` and `._f` in `shared/` publishes only the others, its status is `clean`, and `kleya space ws release` names none of them, but still names a real ref that is not published. These replace the tests that expect the files on the second host.
- `crates/space-nfs/tests/kernel_mount.rs` on macOS: `xattr -w` and `xattr -p` work on a file, `cp` of a file with attributes exits `0`, and the attributes are gone on a second host while the content is there.
- The simulated power failures of the store run with a mix of both kinds of files: no other file or name is lost.

### Measurement

`scripts/bench_mount_checkout.sh` makes the measurements of the table above in a scratch workspace: 100 new files one after another, `git worktree add` of a fixed commit with the default settings, and `ls -lR` with `git status` of that checkout, five times each. It prints medians and the difference of `nfsstat -c`. It runs by hand on a Mac, not in CI, and its results go into the pull request for the state before, after 1, after 2, and with `F_BARRIERFSYNC` for rounds that no `COMMIT3` or `FILE_SYNC` write waits for.

Pull request 2 is accepted if the 100 files take at most 60 % of the time before it. `nordirplus` stays if `ls -lR` with `git status` takes at most twice the time without it. Barrier syncs are worth a pull request if they reduce `git worktree add` by at least another 30 %.

---

## Merge plan

- **Order:** none. Each pull request is mergeable alone.
- **Existing Spaces:** attribute files that are already in a bucket are still shown until the next flush of their workspace, or the next publication of `artifacts/` and `shared/`, leaves them out. The next garbage collection then deletes them. A workspace without edits is not flushed for this reason alone.

---

## Assumptions and open questions

**Assumptions**

- No program depends on the attributes of a file in a Space on another host. Code signatures of macOS programs are in the file or in the bundle and not in attributes, except for some scripts.
- A project that has AppleDouble files under version control is rare enough. On another host such a file is missing in the workspace, and `git status` shows it as deleted.
- `mount_nfs` of macOS writes the magic in the first `WRITE3` of the file. Three files that macOS 27 made in a Space begin with it. If a later call wrote the magic, the calls before it would only be slower and count as edits, and the file would stay on its host all the same. The order of the calls can be seen only on a Mac.

**Decisions**

- *Refuse attribute files?* **No.** If `._<name>` cannot be created, `cp` on macOS copies the file, prints `could not copy extended attributes` and exits `1`, for every file with `com.apple.provenance`. No mount option of `mount_nfs` turns them off for NFSv3.
- *Look into the file?* **At the name and the first four bytes, and no further.** A user's own `._marker` can be empty, so an empty file is one of theirs everywhere, and so is one whose content cannot be read. The name alone would drop a user's own `._config` from every other host without a word, on Linux too, where the name means nothing. Keeping only files with interesting attributes would need a parser for the format.
- *Hide attribute files from every listing?* **No, only in `repo/`, and in `.git` and `.jj` elsewhere.** Git and `jj` read every file in their directories, so they need it: with `._` files beside its tables, `jj` cannot open a repository at all, and `git fsck` fails. The directory of a bare repository with another name, such as `x.git`, is not recognized. Elsewhere hidden files would surprise the user, who could not see why a directory is not empty, and a client that lists with `READDIRPLUS3` would not rename or remove a hidden `._<name>` with `<name>`.
- *Allow attribute files where nothing else can be created?* **Yes, except in `shared/claims/`.** `cp -R src/. ws/dev/` sets the attributes of `src` on `ws/dev/`, for which macOS creates `ws/._dev`. The server refused that with `NFS3ERR_ROFS`, macOS turns every failure to create such a file into `EPERM`, and `cp` ended with status 1 after it had copied everything. No workspace can have such a name, and nothing lists `ws/` to find workspaces. The server still refuses whatever is not an attribute file there, because no other host would get it.
- *Mount with `nordirplus` on macOS?* **Yes, if the measurement below does not speak against it.** With `READDIRPLUS3`, which is the default, the client takes a `._<name>` that a complete listing does not have for missing and does not ask, also when it is about to create it (`nfs_dir_buf_cache_lookup` in Apple's published NFS client). Every failure to create such a file becomes `EPERM` (`open_xattrfile` in `vfs_xattr.c`). So `cp`, `git` and `xattr -w` fail in a directory that was just listed. The server sees no call that it could answer differently. The option costs one `LOOKUP3` for each file after a listing, which the server answers from memory and without a sync. The sources can be older than the macOS that is used.
- *Answer the removal of an attribute file that has gone with its file with success?* **No.** `rm -r` and `cargo clean` list `._p`, remove `p`, and then fail at `._p`, because macOS has removed it with `p`. Before `rm` removes a name, the client looks it up. It finds nothing, and reports that without a `REMOVE3`, so the server has nothing to answer. To be asked, the server would have to say that the file still exists. The [guide](../../docs/spaces.md) names `rm -rf`, which ignores it. This is concluded from how the client works, and `nfsstat -c` on a Mac can confirm it.
- *Number of workers.* **16.** It was the fastest that was measured. A machine with fewer cores loses little, because the workers mostly wait.

**Open questions**

- *Use `F_BARRIERFSYNC` for rounds that only metadata calls wait for?* It keeps the order of writes and does not promise that they have reached the disk when it returns. A new name could then be lost in a power failure although its call was answered, as on a local APFS volume, while `fsync` keeps its promise. **Recommendation:** measure as above, and adopt it if the threshold is met.
