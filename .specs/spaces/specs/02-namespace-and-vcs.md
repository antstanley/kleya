# 02 — Logical Namespace and Version Control Semantics

**Status:** Draft · **Date:** 2026-12-29 · **Owner:** Ant Stanley · **Scope:** spaces

Every host that can mount shows a Space as a single directory tree divided into the four consistency slices defined in [`01-domain-model.md`](01-domain-model.md) (see [`00-overview.md`](00-overview.md) for system shape). Slice rules align filesystem operations with Jujutsu (`jj`) and Git (`git`) on-disk invariants so concurrent multi-geo agents avoid lock contention and repository corruption.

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
│   │   ├── refs/                      # Slice 2: Coord
│   │   │   ├── remotes/space/<ws>/    # What other hosts contribute (written by kleya-spaced)
│   │   │   └── remotes/space-shared/  # Shared values that are not applied here (written by kleya-spaced)
│   │   ├── packed-refs                # Slice 2: Coord
│   │   ├── config                     # Host-local, with managed guardrails; remotes and tracking are Coord
│   │   ├── kleya-space/allowed_signers # Slice 2: Coord (read-only synthesized OpenSSH allowed_signers)
│   │   └── worktrees/<ws>/            # Slice 3: LeasedWorkspace(<ws>)
│   └── .jj/
│       └── repo/
│           ├── store/                 # Slice 1: UnionCas (git_target -> ../../../.git)
│           ├── op_store/              # Slice 1: UnionCas
│           ├── index/                 # Host-local, rebuilt by jj (its type file is UnionCas)
│           ├── workspace_store/       # Host-local (relative ../../../ws/<ws> map)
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

`repo/.git` is an empty bare repository from the first mount on, so that a host can receive commits before a program on it has made any. Its `info/exclude` has the patterns `._*` and `.venv`. The second one is for `uv`, which can make `.venv` a link, and a `.gitignore` with `.venv/` covers only a directory. A mount adds it to a repository whose `info/exclude` is still the one that an earlier version of Kleya wrote. A file that somebody has changed stays as it is.

**Ignored names in a worktree.** Git reads `repo/.git/info/exclude` in every worktree. `jj` reads `info/exclude` only in the Git directory that its repository points to, and after `jj git init --colocate` in a worktree that is `repo/.git/worktrees/<ws>/` ([jj issue 3377](https://github.com/jj-vcs/jj/issues/3377)). So each host keeps a symbolic link to `../../../info/exclude` at `repo/.git/worktrees/<ws>/info/exclude`, and patterns that the user adds to the file of the repository count for `jj` too.

- The server makes it in the transaction of the `MKDIR3` that creates `repo/.git/worktrees/<ws>/`, so it is there before `git worktree add` goes on. A pass that runs later would come after the first `jj` command of a script.
- A takeover of a workspace makes it with the worktree, and a mount makes it in every worktree that lacks it. Whatever else is at that path stays as it is.
- It is no edit, and no snapshot has it. A [local copy](08-local-copy.md) has it on the disk like the rest of the worktree. A file of the user there moves with the workspace, like the other state of a worktree.
- `kleya-spaced` does not set `snapshot.auto-track` of `jj` for this. That setting belongs to the user, a program would come too late with it, and Git does not read it.

**Without a mount.** A host with a [local copy](08-local-copy.md) has `repo/.git/` and its leased workspaces as ordinary files, and nothing else of the Space. So programs there can neither take nor see claims. Commits of other hosts reach its disk by [rules of their own](08-local-copy.md#git), and so do the branches that [come with a workspace](08-local-copy.md#copying-in).

**Extended attributes of macOS.** NFSv3 has none, so the macOS client keeps those of `<name>` in a file `._<name>` beside it, and renames and removes that with the file. The server serves such an **attribute file** like any other, but it stays on its host, in every slice and on every operating system. An attribute file is a regular file whose name begins with `._` and is longer than that, and whose content begins with the four bytes `00 05 16 07`, with which every file of this format (AppleDouble) begins. A file of such a name with other content, an empty one, a directory and a symbolic link are like any other, and so is a file whose content cannot be read. That is no error of the call that asks, so a damaged file can still be removed or replaced. The only files of a user's own that can stay here are therefore AppleDouble files, for example from an archive. The rule comes before `.spaceignore`, which cannot lift it.

- It is in no snapshot, contribution, shared root, artifact or quarantine record, so it does not reach the bucket or another host.
- It does not count as an edit: `Status` never names it, and it neither makes a workspace `pending` nor keeps a local store from being dropped. A change that turns it into something else, or something else into it, is an edit. macOS creates the file empty and writes to it afterwards, so a new one counts as an edit too, and the next flush finds nothing to store.
- What reads refs, `jj` operation heads, objects or claims on this host passes it over.
- Git and `jj` take every file in their directories for one of their own. A listing of a directory in `repo/`, and of any directory `.git` or `.jj` elsewhere and what is below it, therefore leaves attribute files out, and `RMDIR3` there removes them with a directory that has nothing else, as does a `RENAME3` that replaces such a directory. `LOOKUP3` finds them. Everywhere else listings show them, so that a directory that is not empty does not seem to be. A [local copy](08-local-copy.md) has no listing that could leave them out. So the attribute files that a mount would hide stay in the store and are not written to the disk, and one that is there goes with its directory.
- In `shared/` the host decides about their names alone, also while the bucket cannot be reached, and so it does about the creation of every file with such a name, which is empty at first. An attribute file gives way to whatever the shared root has at its path, and does not keep a directory that all other hosts have removed. Such a name is no lock between hosts, because each host creates the file by itself. In `artifacts/` it is never published, so it can be changed at any time.
- A conflict copy of `<name>` gets none. If the daemon itself renames or removes `<name>`, its attribute file stays where it is.
- One that a snapshot of another host contains, because an earlier version or a tampered host stored it, is shown like any file. The next flush leaves it out, and reads its content for that if this host does not have it yet. If the content cannot be read, the file is stored on as a file of the user. In `shared/` and `artifacts/` the next publication takes it out of the shared root. A host with an earlier version then deletes its own copy like any file that another host has removed. A host that may not publish keeps such a file as it is, and `Status` does not name it.
- It is deleted with the tree that it is in, and with the local store, for example when the Space is unmounted. When a workspace is replaced by the tree of another host, its attribute files are deleted.

Attributes such as Finder tags therefore do not move with a workspace. Git and `jj` do not add attribute files by themselves because of [`info/exclude`](#directory-layout-and-slice-routing), which stays on each host. In the mount root, `ws/`, `repo/` and `repo/.git/worktrees/`, where nothing else can be created, attribute files can, because `cp -R` sets attributes on the directory that it copies into and fails if it cannot: those of `ws/<ws>/` are in `ws/._<ws>`. Anything that would leave other content or another kind of object at such a name is refused with `NFS3ERR_ROFS`. An empty file is not, because macOS creates every attribute file empty. It is not stored either, and `Status` does not name it. In `shared/claims/` they cannot be created.

**What is published.** `kleya-spaced` publishes `ws/<ws>/`, except `LocalScratch` paths, and the shared areas `repo/`, `artifacts/` and `shared/`. A writer whose grant is not limited to workspaces publishes these areas in the [shared slices](#shared-slices) `union-cas` and `coord`, which every host merges with what it has. A writer limited to workspaces publishes a [contribution](#contributions) with its workspace, which others see under the name of the workspace. Each file in `shared/claims/` is a stored record of its own. Published repository content is an allow-list:

| Path under `repo/` | Published | Merge rule |
|---|---|---|
| `.git/objects/`: loose objects, and `pack/pack-*` `.pack`, `.idx` and `.rev` files | Yes | Union; a pack without its index, or the reverse, is left out. All snapshots of the root [count together](03-sparse-storage-and-s3.md#shared-slice-publication) |
| `.git/refs/`, `.git/packed-refs`, `.git/HEAD` | Yes, as one effective ref set | Per ref, [below](#shared-slices); the stored value of a symbolic ref wins |
| `.git/config`: `remote.<name>.url`, `pushurl` and `fetch`, `branch.<name>.remote` and `merge` | Yes, except URLs that contain credentials or that Git hands to another program | Per key; the stored value wins a conflict |
| `.git/worktrees/<ws>/`, except `*.lock`, `config.worktree` and the [link to `info/exclude`](#directory-layout-and-slice-routing) | In the workspace's `worktree_tree`; each host writes `gitdir` and `commondir` itself | Single writer |
| `.jj/repo/store/`, `op_store/`, and the `type` file of every store, including `index/` and `submodule_store/` | Yes | Union |
| `.jj/repo/store/extra/heads/`, `op_heads/heads/` | Yes | Set: the additions of every host, without the heads that a host has replaced |
| `.git/refs/stash` and its reflog | No; keeps the local store while a stash exists | None |
| Everything else, including `.git/hooks/`, `.git/info/`, other reflogs and config keys, and the `jj` index | No; host-local and deleted with the local store | None |

Temporary files, `*.lock` files, commit-graphs, multi-pack indexes and `objects/info/alternates` are never published. A repository with `reftable` refs, SHA-256 objects or `objects/info/alternates`, or that is a partial or shallow clone, stays on its host with everything in it, and `kleya space status` gives the reason.

**A deleted or replaced repository.** Deleting `repo/.git` on one host deletes no branch on the others. While `.git/HEAD` is missing, the host shares nothing of its repository, and `status` says so. The next mount or `git init` makes an empty repository, and one without objects and refs takes everything from the store again. A new repository with commits of its own is merged as if this host had never seen the shared one: what it lacks was not deleted, and a branch that differs is a diverged one. The daemon tells the two apart by the inode numbers of `.git/refs/` and of the store of `jj`, which it keeps with the bases. A [lost](#git-git-worktree-mechanics) `.git/config`, or a `packed-refs` that is gone although it was there, deletes no key and no ref either. Deleted `jj` operations come back in the same way.

**A file without its content.** The content of a file in `artifacts/` or `shared/` can be neither on this host nor in the bucket. If a root names that file as this host knows it, the host publishes nothing of that slice, and `status` names the file. Leaving it out of the listing would delete it on the hosts that still have the content. A file that only this host has is left out and reported. Damage of the local store is no deletion either: if a name has no inode there, or `artifacts/` or `shared/` itself is missing, the host publishes nothing.

**Who may change what.**

| Data | Writer with an unlimited grant | Writer limited to workspaces |
|---|---|---|
| Git objects, including the commits that `jj` makes | Shared | Contributed, and visible to every host in the same place |
| Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/remotes/space/<ws>/<branch>`; tags and remote-tracking refs only move with the workspace; other refs stay local; shared refs do not move |
| Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/remotes/space/<ws>/head` |
| `jj` operations and bookmarks | Shared | Bookmarks appear on other hosts like branches; operations only move with the workspace |
| Repository config | Shared keys | Stays local |
| `artifacts/` | Shared | Appear on other hosts under `artifacts/.ws/<ws>/`. Replacing or removing a shared file returns `NFS3ERR_ROFS` |
| `shared/claims/` | Create, and change or release any claim | Create, and change or release its own claims |
| Rest of `shared/` | Read and write | Read-only: changes return `NFS3ERR_ROFS` |

Other hosts check the grant in every record as well, so a limited writer that changes the bucket directly moves no shared ref and no shared file either.

**Unpublished data.** An area is **unpublished** while it holds a change that is not in the store. The change is **pending** if this host will publish it once it is online and has a live grant with the same access. Otherwise it stays on this host, like a stash, a note of a limited writer or an unfinished artifact, and `kleya space status` lists it under `local_only`. Reflogs, hooks and what else the table calls host-local do not count. The local store of a Space with an unpublished area is [retained](05-loopback-nfs-and-recovery.md#retained-local-store) when the Space is unmounted. `kleya space status`, `unmount` and `kleya terminate` name these areas, and `ws release` warns if `repo/` is one.

---

## Shared slices

A host with an unlimited grant compares each shared name with its **base**: the stored value that it last applied or published. The bases are in the encrypted local store and survive a restart. A stored value that was seen but not applied does not become the base, because the local value would then look like a newer change and undo it. How a publication and its application proceed is in ["Shared slice publication"](03-sparse-storage-and-s3.md#shared-slice-publication).

| Since the base | Result |
|---|---|
| Only this host changed the name, also by a rewrite or deletion | The local value is published |
| Only the store changed it | The stored value is applied here |
| Both have the same value | Nothing to do |
| Both changed a ref, and one commit contains the other | The containing commit is kept |
| Both changed it otherwise | The stored value keeps the name, and the local one is published beside it |

**Git refs.** The second commit of a diverged branch is at `refs/heads/space-diverged/<branch>-<endpoint_short>`, and that of another ref at `refs/space-diverged/<name>-<endpoint_short>`. For `refs/remotes/` the stored value stands. A deletion on one side and a move on the other count as diverged, and so do names that Git cannot hold together, such as `feat` and `feat/x`. If a commit is missing, so that Git cannot say whether one contains the other, they count as diverged too, which loses nothing. If Git fails for another reason, the pass ends and is repeated. The host that made a copy removes it once the branch contains its commit. If a copy cannot be made, the ref it is for does not change.

`kleya-spaced` never moves a branch that is checked out, or being rebased, in a workspace that this host leases, because the files and the index would no longer match it. The stored value appears at `refs/remotes/space-shared/<branch>` instead, and the user merges it or rebases onto it. Until then the next publication does not undo the stored value either. `refs/remotes/space/` and `refs/remotes/space-shared/` belong to `kleya-spaced`, which overwrites other changes there, and are never published. They are separate because a workspace and a branch may have the same name. The daemon takes Git's own `.lock` files into account: a locked ref waits for the next pass. Once the branch is free again, the next pass applies the shared value to it.

**`jj`.** Operations and the heads of the commit tables are shared like files. The heads among the operations have a record each at `refs/op_heads/<op_mac>.sealed`. A new head is published once the leased `jj` workspaces are flushed in the state that it knows, so that no other host sees a working copy whose files are not stored. In a workspace that changes all the time, the heads wait for the flush of one state and are not put off by the next one. A host without any operation head has lost its repository and has not replaced the heads of others, and a record that does not count says nothing about its head: a host that has the operation stores the record again. Operations that two hosts ran at once are merged by `jj` itself in the next command. It can stop with an internal error if two operations have rebased the same commits in opposite directions, and then no command works in the repository any more. The daemon therefore first lets `jj` merge the heads in a copy, which has links to the operations and an empty Git repository that borrows the objects. If that fails, or the daemon finds no recent `jj`, the operations of the other host are not used here, and `status` names the reason. Both hosts keep their work, and the branches are merged as Git refs.

**Diverged branches with `--vcs both`.** The two commits show as a conflicted bookmark in `jj` and as a `space-diverged` branch in Git. Merging them with either tool ends both forms on every host:

- With `git`, merge `space-diverged/<branch>-<endpoint_short>` into the branch, then run `jj git import`.
- With `jj`, run `jj git import` first. It leaves the bookmark at the value that Git has, and brings the other commit as the bookmark `space-diverged/<branch>-<endpoint_short>`. Merge the two, move the bookmark with `jj bookmark set`, and run `jj git export`.

Without the import, `jj git export` refuses the bookmark with `Ref was in a conflicted state from the last import`. Nothing is lost by that: import, set the bookmark again, and export.

**A host with a limited grant** applies the shared slices and publishes nothing in them. It applies shared `jj` operations and merges them with its own, and it applies shared refs by the rules above, but keeps its own value of a branch that it has changed until the shared branch contains it. Meanwhile the shared value appears at `refs/remotes/space-shared/<branch>`.

A new grant that no longer covers shared data takes effect after the changes until then are published. If that fails, unpublished commits and artifacts become contributions, and other unpublished changes stay local and are reported. If a new grant covers it, what the host contributed until then is published as shared.

---

## Contributions

A contribution is what the snapshot of a workspace holds beside its files, in the [`worktree_tree` and `linked_tree`](01-domain-model.md#entities) of its `SnapshotHeader`. It has the authority, the confirmation and the protection from garbage collection that the workspace has. Hosts do not merge contributions: each shows what the others contribute under the name of the workspace. A writer with an unlimited grant contributes only the first two of the following, and the objects that they need and the shared slices lack.

| Directory or file | Content | Carried by |
|---|---|---|
| `worktree_tree` | The files in `repo/.git/worktrees/<ws>/`, except `*.lock`, `config.worktree`, `modules/`, `gitdir` and `commondir` | Every leased workspace |
| `head` in `linked_tree`, like all below | Current commit: the working-copy commit of a `jj` workspace, or else the one that is checked out in the Git worktree | Every leased workspace |
| `repo/.git/objects/` | Every Git object that was made on this host, and those of other hosts that its refs, `head` or index need, or a merge, rebase or similar operation that has not ended, without those that the shared slices hold | Every leased workspace |
| `repo/.git/packed-refs` | The Git branches and `jj` bookmarks that this host has made or moved, the refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc`, and for the next holder the tags and the refs in `refs/remotes/` that are not from `kleya-spaced` | One workspace |
| `repo/.jj/repo/` | `store/`, `op_store/`, `op_heads/` and the `type` files, without the index | One workspace |
| `artifacts/` | The published files of this host in `artifacts/`, without `.ws/` | One workspace |

The one workspace is the first by name that the host leases, its grant permits, and no other host has taken. When that changes, the last one keeps its part until the snapshot of the new one is confirmed. A workspace that was [taken over](#contributions) has it too until then, because the branches that came with it are in no other snapshot of this host. A host that leases no workspace contributes nothing until it leases one.

- **Tags and remote-tracking refs go to the next holder only.** No other host shows them. A tag whose objects are missing here, or whose name is too long, is left out and listed under `local_only`. A remote-tracking ref like that is left out too, and the next `git fetch` brings it back. So is a link such as `refs/remotes/origin/HEAD`, which `jj` does not use.
- **What stays.** Stashes, notes, reflogs, hooks and Git config do not leave a limited host. A branch named `head` or below `head/` does not either, because `space/<ws>/head` is the current commit. `kleya space status` lists under `local_only` what cannot be made again elsewhere, such as stashes, notes, configured remotes, and the `config.worktree` and submodule repositories of a worktree, at most `LEFT_OUT_NAMES_MAX` names.
- **Artifacts are published by a rename.** A file in `artifacts/` is contributed once it was renamed into place, because one that is written directly to its path may be incomplete. Until then, it stays on its host, as symbolic links do. `status` lists such files under `local_only`, again at most `LEFT_OUT_NAMES_MAX`, and `artifacts/` is an unpublished area. The two kinds of [names that no artifact has](#local-scratch-slice-4-and-artifacts-slice-1) are neither contributed nor listed, also if one is the second name of a published file.
- **Repositories that cannot be shared.** One with `reftable` refs, SHA-256 objects or `objects/info/alternates`, or that is a partial or shallow clone, stays on its host with everything in it. `status` gives the reason.
- **One moment.** The files, the refs and the names of objects come from the same read transaction as the files of the workspace. Git and `jj` write objects first and replace refs by renaming, so every captured ref has its objects. Git and `jj` are asked about captured commits and operations by name, after the capture and without a lock. They read through the mount, for at most `CONTRIBUTION_TOOL_TIMEOUT` in all.
- **`jj`.** The daemon reads the working-copy commit and the bookmarks with `--ignore-working-copy` and `--at-operation`, once for each operation head, because `jj` would otherwise merge the heads and write an operation. This needs `jj` 0.39.0 or newer. With an older one, or none, bookmarks stay on this host, and `status` says so. The operations are contributed all the same, so that a workspace of `jj` can go through a host without it. The bookmarks are read in any workspace of `jj` if the one that carries them is not one. The sides of a conflicted bookmark are contributed as `<name>` and `<name>-<first 8 digits of the commit>`.
- **A failure stops no edit.** If the contribution cannot be built or stored, the files of the workspace are flushed all the same. The snapshot then has the contribution of the last one, `status` shows the error, and the daemon tries again as after a [failed flush](03-sparse-storage-and-s3.md#flush). A contribution whose [list of files](03-sparse-storage-and-s3.md#snapshots-in-parts) takes more than `CONTRIBUTION_BYTES_MAX` is such a failure. `git gc` packs loose objects and ends that.

**What other hosts see.** Every host with the Space mounted shows the contributions of all workspaces that it does not hold itself:

| Contributed | Shown on other hosts |
|---|---|
| Branch or bookmark `<branch>` | `refs/remotes/space/<ws>/<branch>` |
| Current commit | `refs/remotes/space/<ws>/head`, so work without a branch is visible too |
| Artifact `<key>` | `artifacts/.ws/<ws>/<key>`, read-only |

A branch and a workspace may have the same name. `refs/remotes/space/` belongs to `kleya-spaced`, which replaces what programs change there. Nothing else in a snapshot is used, whatever a writer puts into it: no hook, config, tag or other ref of another host.

- **When.** A host looks for changed leases when it mounts the Space, when it attaches a workspace, when a peer announces a snapshot or operation heads, and every `SHARED_POLL_SECONDS`. It lists `leases/` and reads only records whose ETag has changed, and of their snapshots only what is new in the contribution: never the list of the files in the workspace, and nothing more if the contribution is the one that it shows. What cannot be applied is tried again after 30 seconds, then after twice as long each time, up to 10 minutes. The kernel may show the older state for up to three seconds more.
- **All or nothing.** A contribution counts as read only if everything that its writer has signed is there. If a [part](03-sparse-storage-and-s3.md#snapshots-in-parts) is missing, damaged or cannot be read, or if the snapshot says that it lacks its contribution, the host goes on to show what it did before, and `status` gives the reason. No branch or artifact disappears for such a reason: only a newer contribution that was read in full replaces what is shown. If the one that is lacking is gone for good, that is the first one that the next holder stores.
- **Objects are checked first.** Git returns an object with the wrong content without an error. So the daemon downloads each contributed object in the background, checks that its content matches its name, and only then puts it into `repo/.git/objects/`. Packs go through `git index-pack`, which builds the index anew. An object that was made to share its SHA-1 name with another fails as well. An object or a pack that fails is left out. If it fails because of this host, for example because its disk is full, everything is tried again instead. Objects and packs larger than `CONTRIBUTED_OBJECT_MEMORY_BYTES` are downloaded on their own, while the host goes on to apply other contributions. Until they are there, `status` says so, and the branches that need them keep the last shown value.
- **Then the refs.** A branch is shown only if every object it leads to is there. Otherwise the last shown value stays, and `status` reports the missing one. Refs, artifacts and the note of what was applied change in one transaction. If Git holds a lock on one of the refs, the change waits for the next attempt.
- **Merging** `space/<ws>/<branch>` is an ordinary Git merge without a fetch. With `jj`, run `jj git import` first. The merged objects become part of the contribution of the host that merged them, which therefore does not depend on the other one.

**Moving a workspace.** A next holder that is limited to workspaces takes the contribution over as its own, in one transaction after the objects are there:

- The state in the worktree directory is replaced, except what stays on each host, so branch, index and an unfinished merge or rebase go on where they were. `gitdir` and `commondir` are written by each host itself.
- Branches and bookmarks become branches of this host. A branch that only the last holder has changed moves, also by a rewrite or deletion, and so does one whose new value contains the local one. A branch counts as deleted only if the contribution has a list of branches, and this host contributed the branch with the same workspace before. One whose commits are missing stays as it is here. If both have changed it differently, or it is checked out in another workspace of this host, the local value stays and the contributed one is kept at `refs/heads/space-diverged/<branch>-<endpoint_short>`. If the branch of the workspace then has another value than the index and the files are from, the worktree's `HEAD` is detached at that commit.
- Tags and remote-tracking refs are written if this host lacks them, and none is deleted. One that this host has deleted or moved since it had the workspace stays so, unless the last holder has moved it too. A tag that has another value here stays, and the contributed one is kept at `refs/space-diverged/tags/<tag>-<endpoint_short>`. Of two values of a remote-tracking ref, the commit that contains the other is kept, or else the contributed one. The next `git fetch` corrects it. If this host has a ref `refs/heads/space-diverged` or `refs/space-diverged`, below which Git keeps no other, the copy is beside it: `refs/heads/space-diverged-<branch>-<endpoint_short>` with `-` for each `/`. In a local copy, the disk [may take two names for one](08-local-copy.md#names-that-the-disk-takes-for-one). Then a branch or tag for which it has no room becomes a copy as well, and such a remote-tracking ref is left out. The host contributes all of them under their own names.
- `jj` operations are added, and their heads come last: in one transaction with all these refs, or in a [local copy](08-local-copy.md) after Git has written the refs. So a program that runs `jj` meanwhile, or a daemon that is killed, never leaves an operation whose refs are still to come. The heads replace those of this host if they contain them. Otherwise both stay, and `jj` merges them in its next command, unless the [trial](#shared-slices) in a copy has shown that it cannot. In that case the operations of this host stay, `status` says so, and the work goes on in a new `jj` workspace from the contributed branches. If none of them leads to the current commit of the workspace, that becomes `refs/heads/space-diverged/<ws>-<endpoint_short>`.
- The artifacts are published on this host too. One whose path has another content here becomes `<name>.conflict-<endpoint_short>`, and the next one `<name>.conflict-<endpoint_short>-2`. If this host has a file where the contribution has a directory, the directory gets such a name. A name that would be longer than 255 bytes loses its end before the suffix. Such copies can be deleted, unlike other published artifacts.

A next holder with an unlimited grant takes only the state in the worktree directory. It would otherwise publish the branches, tags and artifacts of the last holder as shared. The branches and artifacts go on to be shown under `space/<ws>/` and `artifacts/.ws/<ws>/`, also on this host. Its snapshots of the workspace repeat all of them unchanged, with the tags and remote-tracking refs, for the next holder. It drops a branch once a shared one contains it. If its grant is limited to the workspace later, it takes all of them like any next holder: that it lacks a branch does not say that somebody has deleted it. `jj` cannot open a workspace whose operations are missing, so such a holder goes on in a new `jj` workspace from `space/<ws>/head`, and `status` says so.

`status` lists the kept branches and artifacts until they are deleted. `kleya space ws attach` waits up to 8 seconds for the takeover, which otherwise ends in the background. Until it has ended, snapshots of the workspace repeat the contribution unchanged, so nothing is lost if this host stops or gives the workspace back.

A host that lost a workspace keeps its refs and objects, and contributes them through the next one that it leases. The [quarantine](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) has them as well, and [a restore](05-loopback-nfs-and-recovery.md#restoring-and-deleting-a-quarantine) shows them at `refs/remotes/space/<ws>@epoch-<E>/` and `artifacts/.ws/<ws>@epoch-<E>/`. No later contribution changes what is there. It goes when the quarantine is deleted.

---

## Coordination in `shared/`

**Outside `shared/claims/`.** Exclusive and guarded creation, `mkdir`, `symlink`, `link`, rename and removal are decided by the store, so no two hosts succeed. The daemon brings `shared/` up to date with the stored `coord` root and checks the call as a local disk would. It then replaces the root by one in which only these names are different, and makes the same change here, before the call returns.

- **Errors** are those of a local disk that all hosts share, such as `NFS3ERR_EXIST`, `NFS3ERR_NOENT` or `NFS3ERR_NOTEMPTY`. The client of macOS hides two of them from programs: it takes `NFS3ERR_EXIST` for `mkdir`, `symlink` and `link`, and `NFS3ERR_NOENT` for a rename or removal, for the answer to a request that it has sent twice, and reports success. On macOS the server therefore answers `NFS3ERR_ACCES` in these cases, so that only one program believes that it has succeeded. A host with a limited grant gets `NFS3ERR_ROFS` without a request to the store.
- **Content comes first.** The content of a file that gets another name, by a rename or a link, is stored before the name. What others then find under it is complete.
- **Time limit.** A call that is not decided within `CLAIM_TIMEOUT_SECONDS`, or while the store cannot be reached, returns `NFS3ERR_IO`. The reply is held back for that time on every platform. The change may still have taken effect. Before a root is sent, the daemon notes what it is to change, and it looks for that root among the `previous` ones before it repeats the change. If the daemon ends meanwhile, the next one applies what is stored, like a change of another host. A file that then had an unpublished edit keeps its old name beside the new one. What an upload for such a call has stored is used by the next one, so repeating a rename of a large file succeeds in the end.
- **Repeated calls.** A client that has missed the answer gets that of the first call, for at most `CLAIM_REPEAT_LIMIT` and only if no other change has undone it. A creation with the same `createverf3` gets the file of the first one.
- **Everything else is merged.** File contents, attributes, and files that are created without asking whether they exist are published in the background and merged by path. If two hosts change the same file, the stored version keeps the path, and the one published second is kept at `<name>.conflict-<endpoint_short>`. If one removes or renames a file whose content the other has changed, the changed version stays as a new file. Another mode or time alone does not keep it. The first rename or removal on the host with the change fails with `NFS3ERR_NOENT` all the same, because the other host was faster.
- **Files removed while they are open.** The names beginning with `.nfs` that a client gives such files are never stored. For other hosts the file is gone.
- **The first call** in a Space without shared data waits until the shared slices have their first roots.

**Claims.** `shared/claims/` is a flat directory, always present, in which every writer, limited to workspaces or not, can claim a task by creating a file exclusively. Each file is one `ClaimRecord`. Its `workspace` is the one that the host leases, the first by name if there are several, or, if it leases none, the first in its grant. It is `null` for a host with an unlimited grant and no lease. A later change keeps it. Subdirectories, links, renames and names that are not a `ClaimName` return `NFS3ERR_PERM`. Content beyond `CLAIM_BYTES_MAX` returns `NFS3ERR_FBIG`. Modes and times are accepted and not stored. The name `claims` itself cannot be created, removed or renamed in `shared/`, nor can `shared/`. If the local store has an entry `shared/claims`, which only an earlier version can have made, the daemon renames it to `shared/claims.local`, or `shared/claims.local-2` and so on if that is taken, when it opens the store.

- **Create.** The record is written with `If-None-Match: "*"`, or with `If-Match` over one that no longer counts, before the call returns. One host wins and the others get `NFS3ERR_EXIST`. Before it answers a `CREATE3` with that, the daemon reads the record in the bucket. Creation fails with `NFS3ERR_IO` while the store cannot be reached or if it has not answered within `CLAIM_TIMEOUT_SECONDS`, with `NFS3ERR_DQUOT` at `CLAIMS_PER_WORKSPACE_MAX`, and with `NFS3ERR_ACCES` for a reader. The reply is held back for that time on every platform.
- **Creations that fail.** Before the daemon sends a claim, it notes the digest of the record in the encrypted local store, and it deletes the note before it answers. If the answer of the store is lost, the daemon reads the object back and recognises its own record by the digest. If it cannot find out in time, the program gets `NFS3ERR_IO` and the note stays. The daemon then releases that claim when it next reaches the store, also after a crash, since nobody knows of it. An unmount first waits for the changes that are under way and releases such claims, which takes at most `CLAIM_TIMEOUT_SECONDS` in all. The release has the condition of the creation, so a late creation cannot take effect after it. A forced unmount of a store without edits deletes the note, and the claim then lapses with its grant. A crash after the note is deleted and before the client has the answer leaves the claim held.
- **Repeated calls.** NFS clients repeat a call whose answer they have missed. A creation with the same `createverf3` gets the file of the first one. If the client's connection ended while the daemon waited for the store, the daemon goes on, and a guarded creation or a removal that follows gets the outcome of the first one. It never gets the outcome of a call that another program still waits for. A claim that nobody asks for again within `CLAIM_REPEAT_LIMIT`, or before an unmount, is released.
- **Change and release.** Writes replace the content with `If-Match`. Removing the file writes `state = "released"`. If another host has the name by then, the removal fails with `NFS3ERR_NOENT` or `NFS3ERR_IO`. It never fails with `NFS3ERR_STALE`, after which a client looks the name up again and would remove the other host's claim. A limited writer can do either only to a claim of a workspace in its grant, and otherwise gets `NFS3ERR_ACCES`. A writer with an unlimited grant can do so to any claim, for example after an agent has failed.
- **Lapse.** A claim counts while it is `held` and its grant is live and not revoked, by the store's time. Between its requests the daemon estimates that time, so before it replaces a claim that has lapsed it reads the record and the time again. The grant is that of the host that stored the claim last. A record that cannot be verified does not count. Requests of a host whose grant has ended fail with `NFS3ERR_ACCES`, also those that were under way. The daemon signs its claims again when it receives a new grant. Work that outlasts a grant needs a new one before the old expires, or the task can be claimed by another agent.
- **Expiry.** A claim that no longer counts disappears from the directory at once. `kleya space gc` deletes its record after `CLAIM_RETENTION_SECONDS`, and the name stays available throughout. A write over a record that is `CLAIM_REUSE_LOCK_SECONDS` old or older first takes `refs/git_lock.sealed`, so that a collection cannot delete the new claim in place of the old one, and reads the record back before it releases the lock. If it is not known whether that write succeeded, the record is read back under the lock again before the program is told. While a collection holds the lock, that write waits, and it returns `NFS3ERR_IO` after `CLAIM_TIMEOUT_SECONDS`.
- **What other hosts see.** A daemon lists `refs/claims/` when it attaches, when the store can be reached again, when a peer announces a snapshot or operation heads, and every `SHARED_POLL_SECONDS`, and reads the records whose ETag has changed. A claim itself is not announced. The directory can therefore be out of date by up to `SHARED_POLL_SECONDS`, but nothing succeeds because of it. A claim that another host has released can still look taken for that long, because the client's kernel finds the file and does not send a `CREATE3`. A file has a new inode number whenever its name is claimed anew, and its times are those of the claim. At most `CLAIMS_SHOWN_MAX` claims are shown, not counting the host's own, and others follow as soon as there is room. Of more than `CLAIM_RECORDS_MAX` records, only those already shown and those stored last are looked at. A claim that is not shown still stops others from claiming its name.
- **Replacement by another workspace.** Daemons keep these rules, but an agent that uses its bucket access directly can overwrite another's claim with one of its own. Other hosts cannot tell this from a claim made after a release that they did not see, so they show what is stored. A daemon that finds its own claim replaced logs the author.

---

## Jujutsu (`jj workspace`) mechanics

Initializing a Jujutsu workspace (`ws/<ws>/`) writes `ws/<ws>/.jj/repo` containing the relative byte string `../../../repo/.jj/repo` (resolved relative to `ws/<ws>/.jj/`, with `repo/.jj/repo/store/git_target` pointing to `../../../.git`), registers `../../../ws/<ws>` in `repo/.jj/repo/workspace_store/`, and creates `ws/<ws>/.jj/working_copy/` inside Slice 3 (`LeasedWorkspace(<ws>)`).

- Working-copy lock files (`working_copy.lock`), `checkout`, and `tree_state` remain private to `<ws>`'s single-writer lease.
- Commits, trees and blobs in `repo/.git/objects/` reach every host in the [shared slices](#shared-slices) or as [contributions](#contributions). So do `repo/.jj/repo/store/` and `op_store/` from a host with an unlimited grant; those of a limited one only move with a workspace. `jj` rebuilds `repo/.jj/repo/index/` on each host.
- The operation heads in `repo/.jj/repo/op_heads/heads/` are shared as `refs/op_heads/<op_mac>.sealed`, one `OpHeadRecord` for each. Only a writer with an unlimited grant publishes them. The bookmarks of a limited one are read from its operations and shown as Git refs, because `jj` does not export them to Git by itself in this layout.

**Managed setting.** `kleya-spaced` keeps `git.abandon-unreachable-commits = false` in the settings of each `jj` repository that a leased workspace uses, whether that is the one of the Space or one in the workspace itself. Otherwise `jj` hides the commits of a Git ref that is gone, and removes their files from every workspace that is built on them. In a Space, a ref can be gone because another host has deleted it, or because it never came to this one.

- **How.** `jj` keeps the settings of a repository outside of it, in the configuration directory of the user, and finds them by `.jj/repo/config-id`. The daemon runs `jj -R <mountpoint>/ws/<ws> --ignore-working-copy config set --repo git.abandon-unreachable-commits false`, with `HOME` and `XDG_CONFIG_HOME` of the user that it runs as. `JJ_CONFIG` is `/dev/null`, so it reads only the settings of the repository, and commands about settings run no program that these name. Before and after, it asks with `config list --repo --include-overridden` and a template of its own, which finds a value also if one of the workspace is on top of it, or if the user has changed how values are printed. It finds `jj` on its own `PATH`, or else in `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin` or `/usr/local/bin`, because a service manager starts it without these.
- **When.** Before `ws attach` and `mount` answer, before each pass that applies what other hosts have stored, and before each flush, if there is a new `jj` repository or another `config-id` in it than at the last look. So it is there before the refs and operations of another host are, and before a workspace leaves the host. A repository in the workspace brings its `config-id` along from another host but not its settings, so the daemon asks again on each host, after each start, and at each attach, because the user can have deleted the settings.
- **What stays.** A value that the repository has already on this host, also `true`, and all other settings and comments. A value in the settings of the user or in `/etc/jj` does not count, because that of the repository wins.
- **Only here.** A `.jj/repo` that leads out of the Space, is a symbolic link, or has more than `JJ_POINTER_BYTES_MAX` (1 KiB) is not followed. A repository further down in a workspace gets no setting. Mostly it has a Git repository of its own that moves with it, so no ref of it is missing. In one that uses the Git repository of the Space, the user has to make the setting.
- **If it fails**, for example because the home directory cannot be written, `status` says so in `last_error` of the shared data, unless that has another reason to name: `jj may hide commits in ws/<ws>: <reason>`. Nothing else stops. All commands of one look have `JJ_SETTING_TIMEOUT` (5 seconds), and it is tried again after `SHARED_POLL_SECONDS` or with the next attach. If there is no `jj`, only a host with an unlimited grant says so there. A limited one has `jj: …` under `local_only`.
- **What it changes for users.** The commits of a branch that was deleted or pruned stay visible until `jj abandon`. If another host rewrites a commit, both versions can show as divergent until its operations arrive. A workspace on top of it can then be stale, and `jj workspace update-stale` updates it without losing an edit.

The daemon's own questions to `jj` read no settings of the user. They have a private configuration directory in the state directory of the Space, because `jj` stops in a repository with a `config-id` if it cannot write there. The managed setting is made before them, so that `jj` moves the settings that a version before 0.37 has left in the repository or in `.jj/` of the workspace to the user and not to that directory. As long as that has not worked, nothing is asked: `local_only` has `jj: the settings in <path> cannot be moved to your configuration directory yet`, the operations are stored, and a release works. A workspace with a repository of its own is not asked about the operations of the Space either.

---

## Git (`git worktree`) mechanics

When Git worktrees are enabled on a Space (`--vcs git` or `--vcs both`), `kleya-spaced` enforces five invariants on `repo/.git/`:

1. **Relative pointer paths.** `repo/.git/config` has `worktree.useRelativePaths = true` (Git 2.48+), `extensions.relativeWorktrees = true` and format version 1, without which Git refuses the extension. `ws/<ws>/.git` stores `gitdir: ../../repo/.git/worktrees/<ws>` and `repo/.git/worktrees/<ws>/gitdir` stores `../../../../ws/<ws>/.git` (with `commondir` set to `../..`) so mounts at `/Users/<op>/space/<name>` and `/home/ec2-user/space/<name>` resolve identically. Git older than 2.48 refuses a repository with this extension. If a program writes an absolute path below the local mount root into one of the two files, `kleya-spaced` stores the matching relative form.
2. **Lease-bound worktree index.** `repo/.git/worktrees/<ws>/` (`index`, `HEAD`, `logs/`, `commondir`) routes to `LeasedWorkspace(<ws>)`. `git status`, `git diff`, and `git add` run locally with zero network round trips.
3. **Disabled background garbage collection.** `repo/.git/config` has `gc.auto = 0` and `maintenance.auto = false`. Worker hosts never unlink loose objects or rewrite packfiles implicitly. Stored snapshots, packlets and claims are deleted only by `kleya space gc`, which holds `refs/git_lock.sealed` and keeps every object younger than `GC_RETENTION_SECONDS`, as specified in ["Snapshot commit and garbage collection"](03-sparse-storage-and-s3.md#snapshot-commit-and-garbage-collection).
4. **Local ref locks, merged publication.** Git and `jj` lock and update refs on the local mount without waiting for the network, online or offline. Refs reach other hosts through the [shared slices](#shared-slices), where they are merged, or as [contributions](#contributions). `refs/git_lock.sealed` is held during garbage collection and repair, and while an old [claim](#coordination-in-shared) is replaced (`GIT_LOCK_TTL_SECONDS = 15`). It is acquired with `If-None-Match: "*"` and released with `If-Match`. The age of a lock is the store's current time minus the store's modification time for `refs/git_lock.sealed`. A lock younger than `GIT_LOCK_TTL_SECONDS` blocks other writers. An older one may be replaced with `If-Match` on its ETag. A lock that verifies under the stored-record rules, with `acquired_at` as its `record_time`, may also be replaced once its own `expires_at` has passed by the store's time, so a holder can release it early. Nothing inside the lock can extend its life or prevent its replacement, and a lock that cannot be decrypted or verified ages in the same way. A holder that renews its lock writes the object again.
5. **Parallel checkout.** `repo/.git/config` has `checkout.workers = 16`. Each new file waits for a sync of the local store, and calls that wait at the same time share one. Git uses the workers from `checkout.thresholdForParallelism` files on, 100 by default, which is not managed.

**Managed settings.** The config file stays on its host, so each `kleya-spaced` keeps the six settings of invariants 1, 3 and 5 in its own, whether it created the repository or not. It corrects them when it mounts the Space and each time it looks for contributions, unless Git has locked the file. A value that differs is replaced where it is, and one that is missing, or that an included file could override, is added at the end. All other settings, the comments and the mode of the file stay as they are. A repository keeps its format if it has a later version than 1, or if it has version 0 and an extension that `kleya-spaced` does not know, because Git would refuse it afterwards. An empty file is left alone, since a program may be about to write it.

**A lost config.** Git writes `core.repositoryformatversion` into the config of every repository. A file without it, for example an empty one or one with only comments, counts as lost. The shared settings that it lacks were not deleted, so they stay on the other hosts, and the next [pass](#shared-slices) puts them and the managed settings back. Whatever else is in the file stays.

### Merging Nodes

An agent that merges the work of limited agents, such as an orchestrator or a merge queue, runs on a Node attached with [`--shared-write`](04-mesh-and-credentials.md#what-a-grant-for-a-node-allows), or on the owner's own machine. It fetches nothing: contributions are already present as `space/<ws>/<branch>` and `space/<ws>/head`. With `jj`, it runs `jj git import` first and then finds them as `<ws>/<branch>@space`. It merges them into a branch in its own workspace, and [publication](#shared-slices) moves the shared branch.

- **Give it a Node of its own.** Full access belongs to the Node, not to one process, so everything that uses the Space there has it.
- **Do not build or test contributions there.** They come from agents with less access. Limited Nodes run them, and the merging agent acts on the results.
- **Use one merging Node for each branch.** Two are safe, but [diverging results](#shared-slices) are kept side by side and have to be reconciled.
- **Renew the grant.** It expires like any other, after at most 30 days. `kleya space attach <name> --node <handle> --shared-write --grant-ttl-hours <hours>` renews it; only a holder of the root key can do so. Repeat the other options too, because every attach sets them anew: a grant without `--shared-write` takes full access away. `kleya node harness --space` leaves a live grant alone and does not renew it.

An agent that only assigns or follows work needs no full access, unless it writes to `shared/` outside `claims/`.

---

## Beginning in a workspace

A new workspace is an empty directory. A program finds the repository of the Space in it only once it is a Git worktree. `jj` then works on the same Git repository:

| `vcs` | What makes the checkout of `<revision>`, in `repo/` | Then, in `ws/<ws>/` |
|---|---|---|
| `git` | `git worktree add -b <ws> ../ws/<ws> <revision>`: a new branch with the name of the workspace. If that branch exists and is at `<revision>`, `git worktree add ../ws/<ws> <ws>` | — |
| `jj`, `both` | `git worktree add --detach ../ws/<ws> <revision>`. No branch is checked out, because a branch that is does not follow other hosts | `jj git init --colocate` |

In a Space without a commit there is no revision. A new project begins with `git worktree add --orphan -b main ../ws/<ws>`, and with `jj git init --colocate` after it.

**`jj` has a repository of its own in the workspace**, `ws/<ws>/.jj/repo/`, whose Git repository is that of the Space. Its commits and bookmarks are commits and branches in `repo/.git/`, and reach other hosts [like these](#contributions). Its operations are files of the workspace, and move with it.

**A repository of its own**, on the other hand, is any other one at the top of a workspace: a directory `.git`, a file `.git` that names no worktree in `repo/.git/worktrees/`, or a `jj` repository whose Git repository is neither that of the Space nor the one that `.git` names. Its commits are only files of the workspace: no other host shows them. `kleya` changes nothing about it, and `kleya space status` says so. One in a directory further down is not looked for, because a test or a tool can make many of them.

**`jj git init` in `repo/`** fails with `The target repo already exists`. That is intended: a checkout there would have no place for its files, since [nothing can be created in `repo/`](#directory-layout-and-slice-routing).

---

## Unattended commit signing (`git` and `jj`)

When `SpaceConfig.commit_signing` is `true` (default), acquiring or attaching a writer lease (`ws attach`, `space attach --node`) mints an ephemeral per-(workspace, epoch) composite `mldsa65-ed25519` subkey in `kleya-spaced`'s `Zeroizing` RAM (`cert_id = blake3::hash(b"kleya-space-commit-key-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`), and publishes a signed `CommitSigningCert` to `commits/certs/<cert_mac>.sealed` (where `<cert_mac>` is hex `blake3::keyed_hash(&k_name, cert_id.as_bytes())`, attested either directly by the operator's root `HybridSigningPublicKey` or by the holder's writer `SpaceGrant`, with `expires_at` capped by `SpaceGrant.expires_at`).

- `repo/.git/kleya-space/allowed_signers` is a deterministic read-only (`NFS3ERR_ROFS` on direct POSIX writes or unlinks) virtual `Coord` file synthesized locally by `kleya-spaced` from the verified `CommitSigningCert` set in `commits/certs/*.sealed` (ordered by `cert_id`, formatting `<author_email> namespaces="git",valid-after="<UTC>",valid-before="<UTC>" ssh-ed25519 <pub>`), eliminating multi-writer file races and unauthenticated signer injection.
- `kleya space exec --ws <ws> <space> -- <program> [arg...]` configures `git` (`gpg.format = ssh`, `commit.gpgsign = true`, `user.signingkey = key::ssh-ed25519 <pub>`, `gpg.ssh.program` with the path of the running `kleya`, `gpg.ssh.allowedSignersFile` pointing to `repo/.git/kleya-space/allowed_signers`) through environment variables without writing private keys into the mount. For `jj` it sets `JJ_CONFIG`, as described [below](#signing-with-jj).
- **The signing program.** Git accepts one executable there, without arguments, and calls it like `ssh-keygen`. `kleya` therefore treats a first argument `-Y` as `kleya space sign-commit -Y`. `kleya space exec` names its own executable in `exec-env`, as an absolute path without symbolic links, so no further file has to be installed. `sign-commit` accepts every option that Git passes: `-U` (the key is in an agent), which it ignores for `sign`, and `-O` and `-r` (options and revocation file for verifying), which it passes to `ssh-keygen` for the other operations. An option that it does not know is refused, so that a signature is never checked less strictly than Git asked for. Space and workspace come from `KLEYA_SPACE` and `KLEYA_SPACE_WS`.
- Because `git` and `jj` pass the unsigned commit buffer `P` to `sign-commit` on stdin and compute the VCS `commit_id` only after embedding the returned `SSHSIG`, `kleya-spaced` keys attestations on `payload_blake3 = blake3::hash(P)`. On each `-Y sign` request over `caps/spaces/<space>.sock`, `kleya-spaced` checks that its workspace lease epoch is still unfenced and `now < cert.expires_at`, emits a standard OpenSSH `SSHSIG` (`namespace = "git"`) from the subkey's `Ed25519` half (`sshsig_blake3 = blake3::hash(sshsig_pem_bytes)`), and records a detached `CommitAttestation` signed by `CommitSigningCert.commit_public_key` (`HybridSignature` over the `commit-attestation` CBOR transcript binding `cert_id`, `vcs`, `payload_blake3`, and `sshsig_blake3`, with optional `commit_id`) under `commits/sigs/<payload_mac>.sealed` (`<payload_mac> = hex(blake3::keyed_hash(&k_name, payload_blake3.as_bytes()))`, queued in the local encrypted journal while offline and flushed with Slice 1 objects before ref updates). `kleya space sign-commit` also implements `-Y find-principals`, `-Y check-novalidate`, and `-Y verify` against `allowed_signers` so `git log --show-signature` and `git verify-commit` verify signatures inside `kleya space exec`.
- Releasing a lease, unmounting, `SpaceGrant` expiry, or HTTP `412` epoch fencing immediately zeroizes the in-memory commit-signing private key. `kleya space verify-commit <space> <rev>` resolves `<rev>` via `kleya-spaced`, extracts its embedded `SSHSIG` and unsigned commit payload `P`, derives `payload_blake3` and `<payload_mac>`, fetches `commits/sigs/<payload_mac>.sealed` and `commits/certs/<cert_mac>.sealed`, and verifies (1) `CommitSigningCert`'s root or `SpaceGrant` `HybridSignature` chain back to `SpaceId`, (2) `CommitAttestation`'s `HybridSignature` under `commit_public_key`, with the certificate and the attestation each judged at its own storage time, and (3) the embedded `SSHSIG` over `P` under `commit_public_key`'s `Ed25519` half.
- For signing, `now` and the attestation's `created_at` are the store's time. While the store cannot be reached, they are the daemon's estimate of it; see ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records). The host's wall clock is not used.
- An attestation must reach the store before its certificate expires, with `RECORD_TIME_SKEW_SECONDS` of tolerance. A commit signed offline whose attestation cannot be stored by then is reported as not verified, also by the daemon that signed it, because nothing would distinguish it from one signed after expiry. Sign such commits again under the current lease.
- A commit whose certificate has a grant that a revocation ends verifies only if both the certificate and the attestation reached the store by `revoked_at`. Certificates under a grant that the member was given later are not affected. An attestation that arrives later is refused even if the commit was made before, because nothing distinguishes the two. In `allowed_signers`, `valid-before` is the earlier of the certificate's `expires_at` and that `revoked_at`. Plain `git verify-commit` compares it with the date in the commit, which the signer chooses, so only `kleya space verify-commit` enforces the revocation.

### Signing with `jj`

**`jj` signs commits when it pushes them**, not each time that it takes a snapshot. Until then `jj log` shows them as unsigned. `jj sign -r <revisions>` signs at any other time, for example work that is merged inside the Space and never pushed by its author. Signing gives a commit a new ID, and rebases what is built on it.

`kleya space exec` sets `JJ_CONFIG` to a list of paths, of which a later one wins:

1. If the caller has no `JJ_CONFIG`: the paths that `jj config path --user` prints. Before them come `/etc/jj/config.toml` and `/etc/jj/conf.d`, as far as they exist, because `jj` reads them only while `JJ_CONFIG` is not set. `jj` older than 0.43.0 never reads them, and does not get them. With settings of the system, the paths of the user are also at the very start of the list, because `jj config set --user` writes to the first file in it that exists.
2. If the caller has one: its paths, unchanged. Only the directory that an outer `kleya space exec` has added is left out. An empty `JJ_CONFIG`, with which `jj` reads no settings, stays a choice of the caller there too.
3. The directory `jj/<space>/<ws>/revset` in the [runtime directory](../../core/specs/03-capability-bus-ipc.md), which only `kleya` writes (mode `0500`), with the file `kleya.toml`. It has no secret and stays there after an unmount.

| Setting in the file | Value |
|---|---|
| `signing.behavior`, `signing.backend` | `"drop"`, `"ssh"` |
| `signing.key`, `signing.backends.ssh.program`, `signing.backends.ssh.allowed-signers` | As for Git above, the key without `key::` |
| `revsets.git-sign-on-push` | `"~signed() & mine()"`. For `jj` older than 0.47.1, which does not know it, `git.sign-on-push = true` instead, in the directory `switch` in place of `revset` |
| `git.abandon-unreachable-commits` | `false`, the [managed setting](#jujutsu-jj-workspace-mechanics), for a repository that the daemon has not seen yet |

The signing settings replace those of the user, as they do for Git, because the user's own key is not on a Node. All others stay. `jj config set --user` goes on to write to the user's file. If that does not exist yet, it fails with the path of the directory of `kleya`, or of a file in `/etc/jj`, in its message, and the user has to create the file first. No mode stops root there, so for root `exec` creates the file, empty, if the caller has no `JJ_CONFIG`.

Two differences remain. Settings of the repository or workspace (`jj config set --repo`) win over the list, so a user who has set another `signing.backend` or `signing.backends.ssh.program` there signs with their own key. `signing.key` alone changes nothing, because `kleya` always signs with the key of the workspace. And `ui.editor` and `ui.color` in `/etc/jj` win over `EDITOR`, `VISUAL` and `NO_COLOR`, because `jj` takes every path in `JJ_CONFIG` for one of the user.

- **Without signing**, `JJ_CONFIG` stays as it was: without `jj` on the `PATH` of `exec`, or without `commit_signing`. The same holds if `jj` is older than 0.39.0, reports a mistake in the user's settings or does not answer within `EXEC_JJ_TIMEOUT_SECONDS`, or if the file cannot be written. `exec` then says on stderr why `jj` does not sign, and starts the program.
- **If the daemon cannot sign**, `jj git push` fails with its message, exits `255` and pushes nothing. All other commands work, because they need no signature.
- **A push without a signature** is possible: outside `kleya space exec`, and with `git push`, because Git signs no commit that exists. `jj` also leaves commits of other authors unsigned, and those that it takes for immutable. A remote that wants signatures has to demand them itself.

---

## Local scratch (Slice 4) and `/artifacts` (Slice 1)

`.spaceignore` at `ws/<ws>/.spaceignore` (seeded with built-in defaults `**/target/`, `**/node_modules/`, `**/.venv/`, `**/__pycache__/`, `**/.pytest_cache/`, `**/*.local`, `**/.env.local`) marks matching subtrees as Slice 4 (`LocalScratch`).

- Slice 4 paths exist inside the lease-holder's encrypted local NVMe upper extent store and remain invisible to snapshot hashing, S3 uploads, and remote read-only observers.
- Slice 4 directories are in place inside `kleya-spaced`'s encrypted loopback upper store, encrypted at rest under its memory-only key. Programs under `kleya space exec` are the exception: pnpm, uv and Cargo keep packages and intermediate build files [unencrypted on the host](09-host-files.md), and Slice 4 then has the links to them.
- `kleya space scratch path <space>` prints the mounted Space's host-local `<mountpoint>/scratch` directory path, and `kleya space scratch clean <space>` removes temporary entries inside it without affecting replicated workspace slices.
- Build outputs and datasets are published at `artifacts/<key>`, by a rename or by `kleya space artifact publish`. They are inspected with `kleya space artifact list` and copied out with `kleya space artifact get`.

**Publishing an artifact.** A regular file in `artifacts/` is published once it is renamed into place there, by itself or with a directory that contains it. It is then complete, and its content cannot change: writing to it, a change of its attributes, another link to it and renaming it fail with `NFS3ERR_ROFS`. A new version replaces it as a whole when another file is renamed to its path. A host with a limited grant can neither remove a published artifact nor replace one that the shared slices hold. A file that a program writes directly to its final path is not published, because nobody can tell when it is complete. It stays writable until it is renamed. A file that leaves `artifacts/` can be written to again, unless another name of it is still in `artifacts/`. Two kinds of names never make a file an artifact and are not listed: those that begin with `.kleya-publish-`, and those that an NFS client gives to an open file that is deleted (`.nfs` with a number). The same holds for everything in a directory with such a name.

Before an NFS client replaces or removes a file that a program has open, it renames the file to a `.nfs` name, and removes that once the program has closed it. For a published file, `kleya-spaced` answers this rename with success but adds the `.nfs` name and keeps the key. The program can therefore read the earlier version to its end, a new version takes over the key in one step, and a crash in between loses neither. The `.nfs` name can be removed. If a program tries to delete an artifact that is open, its client reports success although the artifact stays, on every host.

`kleya space artifact publish` writes the file under a `.kleya-publish-` name in `artifacts/`, has it stored and checks its length. It refuses a source that is not a regular file, and one whose length or modification time changes while it is copied. Only then does it create the directories of the key and rename the file to it. After an error, a full disk, Ctrl-C or `SIGTERM` (both exit `130`), the key has what it had before and no other file is left. If the daemon does not answer, an interrupted command gives up after `ARTIFACT_INTERRUPT_SECONDS_MAX` (20 s) and says that a file can be left, but its process ends only when the kernel stops waiting for the mount. An unfinished file that is left, as after a crash, is removed by a later `publish` `ARTIFACT_STAGED_AGE_MAX_SECONDS` (one day) after its last write. While a `publish` runs it holds a lock on its file, so that this never takes the file of one that is slow, whatever the clock says. Of several commands that publish the same key at once, the last rename wins. A key is a relative path of at most `ARTIFACT_KEY_BYTES_MAX` (4,096 bytes) without empty, `.` and `..` names, and each name has at most `FILE_NAME_BYTES_MAX` (255) bytes. It must not name a directory, begin with `.ws/`, have one of the two kinds of names above, or lead out of `artifacts/` through a symbolic link, also one that is put in place while the command runs. Keys that differ in case or in their Unicode form are different.

**Sharing artifacts.** Hosts with an unlimited grant publish their artifacts in the [shared slices](#shared-slices), and also that they have replaced or removed one. That takes effect if the path still has the value that this host last saw. Otherwise the stored version keeps the path, and the local one is published at `<name>.conflict-<endpoint_short>`. Two versions with the same content are not a conflict. A file that is not published makes room under such a name if another host publishes an artifact at its path. A directory that another host has removed stays while it holds files that are not published.

---

## Assumptions and open questions

**Assumptions**

- An exclusive creation succeeds for a program only if the server has answered a `CREATE3`. An NFS client may refuse one by itself if its `LOOKUP3` finds the file. Measured on 2026-12-24 with five mounts of the Linux client: ten programs (`set -o noclobber` in bash, `open` with `O_CREAT|O_EXCL`, and Python's mode `x`) claimed the same name at once, three of them after listing the directory, and every name was released and claimed a second time. In 1,000 rounds each over MinIO, AWS S3 and Cloudflare R2, every round had exactly one winner. Losing took 29, 123 and 319 ms at the median, and 1.1 s at most. The Apple client is only tested with several mounts on one host.
- Exclusive creation outside `shared/claims/` holds under the same conditions: each of 1,000 rounds on S3 and on R2 had one winner. A request took 0.18 s at the median on S3 and 0.54 s on R2, and at most 3.2 s.
- Merging a diverged branch with `jj` or with Git ends both of its forms. Measured on 2026-12-24 with two hosts: in 740 conflicts, resolved in turn with `jj` and with Git, the other form was gone on both hosts after two looks, and no conflict came back.
- `SLICE_CAS_ATTEMPTS_MAX` is enough for the hosts of a Space. Measured on 2026-12-24 with a store in memory and a round trip of 50 ms: when 5 hosts each published a commit every minute, 99 % of 2,858 publications needed at most 2 attempts, and none more than 5. With 10 hosts that each published every 10 seconds, 1 % gave up after 8 attempts, and with 20 hosts every 30 seconds 6 % did. What a host gives up it publishes with its next look, and no commit was lost. A Space with more than about 30 publications a minute should have fewer hosts with full access.
- Contributions are followed often enough with `SHARED_POLL_SECONDS`. Measured on 2026-12-24 with a store in memory: an idle host that holds one workspace made 419 requests in an hour, in a Space with 20 other workspaces and without peers. That is about 306,000 in a month, and the look for claims adds about 88,000.
- How soon commits are visible elsewhere depends on the size of the repository, because Git reads it through the mount. Measured on 2026-12-25 with 100,000 files, 460,000 objects, ten agents, and 11 hosts on one machine, each with a connection limited to 100 Mbit/s. The goal is 75 seconds for 99 %. All runs met it for commits that have no large file below them in their branch.
  - Each agent had 2,000 of the files checked out and committed every 6 seconds: without peers, half of the commits were visible on another host within 24 seconds and 99 % within 44. With peers, which announce them, it was 7 and 15 seconds. Without them, a file of 500 MiB took up to 162 seconds, and commits on top of it are visible only after it.
  - Each agent had all files checked out: 99 % were visible within 57 seconds, and with a commit every 12 seconds within 48. With peers, that was 18 seconds.
- A small commit costs a receiving host many times its size. In the run with all files checked out, a commit every 12 seconds and no peers, the host received 76 MB for 5.9 MB of new chunks. The headers of packlets were 29.4 MB of that, and the snapshots 5.3 MB.
- Git 2.48 or newer and `jj` 0.39.0 or newer are installed on Kleya Nodes by the bootstrap template; operators need them on their own machines too, because older versions of Git refuse the repository of a Space.

**Decisions**

- *Headless `repo/` directory.* **Forbid a working-tree checkout in `repo/`.** Eliminates contention on a root `.git/index` and colocated `.git/HEAD` across machines.
- *Merge, not lock.* **Hosts publish refs when they can and merge what differs.** A lock over the network would stop Git and `jj` while a host is offline. No commit is dropped, because the second one of a diverged branch gets a name of its own.
- *Names in `shared/` are decided by the store.* **One conditional write of the `coord` root for each call.** Merging would let two hosts both succeed in creating a lock file. The cost is a few requests for each such call, so programs that change many names should do so in `artifacts/` or in a workspace.
- *Both forms of a diverged branch.* **Keep the `space-diverged` branch beside a conflicted bookmark.** `jj git import` resolves a conflicted bookmark to the value in Git, and without the branch the other commit would then have no name.
- *Claims have their own records.* **One object for each claim instead of a change to a shared root.** Limited agents can then take part without being able to sign shared data, and claims do not contend for one object.
- *Claims coordinate; they do not protect.* **They keep cooperating agents from doing the same work twice.** An agent with bucket access can delete or overwrite a claim. An irreversible action needs its own safeguard.
- *Claims lapse with the grant.* **No separate expiry or heartbeat.** An agent whose Node is gone frees its tasks without an operator, at the latest when its grant ends.
- *Note a claim before it is sent.* **Undo what no program was told of.** A creation that has failed for its program could otherwise block the task until the grant ends. The cost is two transactions of the local store for each claim.
- *No commit is hidden because of a ref.* **A setting of `jj`, in every repository of a Space.** Refs and operations of several hosts cannot always arrive in an order that `jj` reads correctly: a branch that another host deletes, moves back or prunes looks the same in any order. The price is that commits of deleted branches stay visible until `jj abandon`.
- *Tags and remote-tracking refs go along.* **To the next holder, not to every host.** The operations of `jj` name them, and a missing one deletes the bookmark. Others have no use for them.
- *`jj` signs at the push.* **Not each snapshot.** Three commits with twelve edits took 15 signatures the other way, 3 more for one rebase, and 3 in all at the push. With a signature for each snapshot, not even `jj status` would work while the daemon cannot sign.
- *Hold the reply for the Git lock.* **Wait instead of returning `NFS3ERR_JUKEBOX`.** Clients repeat after 4 to 16 s, which is most of `CLAIM_TIMEOUT_SECONDS`.
- *Scratch in place, packages on the host.* **Ignored directories stay in the encrypted local upper store, and pnpm, uv and Cargo keep what they install or build in [host files](09-host-files.md).** Writing tens of thousands of files into the mount takes minutes. Each of the three has a setting for this. Kleya moves no directory by itself, because npm and `python -m venv` do not accept a link in its place, and Node.js looks for peer dependencies beside the real path of a package.
- *Contributions travel in the workspace snapshot.* **No record type of their own.** The lease already gives them a single writer, authority, confirmation and protection from garbage collection.
- *Contribute every own object.* **Do not work out which ones the branches need.** That takes no Git command and cannot leave out an object that a program was just about to use. The cost is that objects which no branch needs any more are kept until `git gc` deletes them.
- *Check contributed objects.* **Download and verify them before Git can see them.** Git looks in packs before loose objects, so a writer could otherwise replace a file in the history of others. The cost is that contributions do not hydrate on demand.
- *Never move the branch of another workspace.* **Keep the contributed value beside it.** Moving it would make the next commit there undo the other host's work without a word.
- *Hooks and config stay on the host.* **Both can run commands.** Sharing them would let a writer run code on every other host.
- *A repository of `jj` for each workspace.* **`jj git init --colocate` in the worktree**, and not `jj workspace add` from a repository of the Space. It is one command that a user can type, and Kleya itself is developed that way in a Space. What is lost is one operation log for all workspaces, which [a change spec](../../changes/2026-12-26-space_repository.md) would bring.
- *A new branch only with `git`.* **`jj` gets a detached `HEAD`.** A branch that is checked out does not follow other hosts, and `jj` would set its bookmark back. With Git alone, commits on a detached `HEAD` are easily lost.
- *The empty directories in `repo/.jj/repo/` stay.* **The message of `jj` is explained, not avoided.** Without them, the operations of other hosts would have no place, and `jj git init` in `repo/` would succeed and then fail at the first file.

**Open questions**

- Should `target/` of Cargo leave the mount too? [A change spec](../../changes/2026-12-26-packages_outside_the_mount.md) proposes it for the intermediate files.
