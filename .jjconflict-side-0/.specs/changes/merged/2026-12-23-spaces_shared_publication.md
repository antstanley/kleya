# Change: Publish shared Spaces data between hosts

**Status:** Merged · **Merged:** 2026-12-25 · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

`kleya-spaced` will store the Git and Jujutsu repository, `artifacts/` and `shared/` in the bucket and apply other hosts' changes to them, so a commit made in one workspace is available in every mounted copy of the Space. Writers with access to the whole Space update the shared slices directly. Writers limited to a workspace publish commits and artifacts under that workspace's name and can claim tasks in `shared/claims/`. `--shared-write` gives a Node full access, for example to an agent that merges the work of others. Conflicting updates are kept side by side, never dropped.

---

## Motivation

The canonical pages describe one repository shared by every host. The records for it exist (`SliceRoot`, `OpHeadRecord`) and are verified when read, but nothing writes them, and the daemon ignores the announcements peers send. Only `ws/<ws>/` is uploaded. As a result:

- A commit is visible only on the host that made it, unless pushed to a Git remote.
- A workspace attached on a second host has its files but not the commits, branch or index they belong to.
- `kleya space artifact get` finds only artifacts published on the same host.
- An exclusive create in `shared/` succeeds on two hosts at once, so it does not work as a claim.

A `SliceRoot` requires a writer grant that is not limited to workspaces. Every grant made with `--ws` is limited, which includes Nodes started with `kleya launch --space`. Publishing through slice roots alone would therefore leave out most agents. Relaxing the rule would let any agent move any branch.

[Durable Spaces edits](2026-12-23-spaces_durability.md) keeps this data from being deleted. This change makes it shared.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`01-domain-model.md`](../../spaces/specs/01-domain-model.md) | Add publication and claim limits, `ClaimRecord` and root marks; extend `SnapshotHeader`, `SliceRoot`, `LeaseMarks`, `OpHeadRecord`, `LocalStoreRecord` and `DurabilityStatus`; narrow `GitRefLock` |
| [`02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md) | Define what is published in `repo/` and where contributions appear; replace global Git ref locks with a merge rule; make changes in `shared/` atomic; add claims and merging Nodes |
| [`03-sparse-storage-and-s3.md`](../../spaces/specs/03-sparse-storage-and-s3.md) | Add the publish and apply procedures and claim records; count changes in `linked_tree` as edits; restrict `OpHeadRecord` to unlimited grants; remove `refs/git_refs.snap` |
| [`04-mesh-and-credentials.md`](../../spaces/specs/04-mesh-and-credentials.md) | Define what a limited grant restricts; sign unlimited grants only for the owner's own mount and `--shared-write`; act on announcements |
| [`05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | Update the write rules, the flush step of a teardown, the outage matrix and the operations that fail while offline |
| [`06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | Add `--shared-write`; publish on unmount; report shared state and conflicts; keep a live grant in `kleya node harness`; repair shared roots with `recover --shared`, and leave claims out of it |
| [`06-launch-and-connect.md`](../../06-launch-and-connect.md) | Do not confirm a Space with a pending shared change when terminating a Node |
| [`02-cli-surface.md`](../../02-cli-surface.md) | Add `--shared-write` to `kleya launch` and `kleya node harness` |
| [`01-command-tree.md`](../../cli/specs/01-command-tree.md), [`03-provisioning-and-orchestration.md`](../../cli/specs/03-provisioning-and-orchestration.md) | Update the `kleya space attach` and `kleya launch` synopses |
| [`08-testing.md`](../../08-testing.md) | Add two-host coverage |
| [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../../docs/spaces.md), [`docs/cli-reference.md`](../../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) and [`skills/using-kleya/`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `SHARED_POLL_SECONDS` | `30` | Interval for checking the store for other hosts' changes |
> | `SLICE_CAS_ATTEMPTS_MAX` | `8` | Merge-and-retry attempts in one publication before backing off |
> | `CLAIM_TIMEOUT_SECONDS` | `10` | Limit on one coordinated operation in `shared/` |
> | `ClaimName` | `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$` | File name in `shared/claims/` |
> | `CLAIM_BYTES_MAX` | `4_096` | Content of one claim |
> | `CLAIMS_PER_WORKSPACE_MAX` | `64` | Claims that a daemon holds at once for one workspace |
> | `CLAIM_RETENTION_SECONDS` | `2_592_000` | Age (30 days) at which garbage collection deletes a claim that no longer counts |
> | `CLAIM_REUSE_LOCK_SECONDS` | `2_505_600` | Age (29 days) from which replacing a claim record needs the Git lock |

Append to the compile-time assertion list:

> `CLAIM_TIMEOUT_SECONDS < GIT_LOCK_TTL_SECONDS` and `CLAIM_REUSE_LOCK_SECONDS + GC_RETENTION_SECONDS <= CLAIM_RETENTION_SECONDS`.

In the paragraph on `SpaceId`, add `ClaimRecord` to the member-signed records, and add `OpHeadRecord` to the records that need a writer grant whose `workspaces` is empty.

### `01-domain-model.md` → Entities (Add)

> - **`ClaimRecord`** — member-signed record at `refs/claims/<claim_mac>.sealed` for one file in `shared/claims/`. It holds the `name`, the `workspace` that holds the claim (`null` for a host without one), `state` (`held` or `released`), `content_b64`, `claimed_at`, the author's endpoint and the grant.

### `01-domain-model.md` → Entities (Modify)

Append to the `SnapshotHeader` entry:

> A `leased-workspace` snapshot may carry `linked_tree`, the digest of a directory that belongs to the workspace but lies outside `ws/<ws>/`. Its `worktree/` holds `repo/.git/worktrees/<ws>/`, so the workspace's branch, index and per-worktree refs move with its files. Its `head` file names the workspace's current commit. Its `repo/` and `artifacts/` hold the **contribution** of a writer whose grant is limited to workspaces.

In the `GitRefLock` entry, replace "held during `.git/refs` updates and garbage collection" with "held during garbage collection and repair, and while an old claim record is replaced". In the `OpHeadRecord` entry, `workspace` may be `null`, for a host that leases none. In the `LeaseMarks` entry, add that the file also holds a mark for each `SliceRoot`. In the `LocalStoreRecord` entry, `flushed` also requires that no shared change is [pending](../../spaces/specs/02-namespace-and-vcs.md#directory-layout-and-slice-routing). Append to the `DurabilityStatus` entry:

> `shared` (`SharedPublicationStatus`) says whether shared changes are pending, whether this host publishes them directly or as a contribution (`scope`), and which refs and paths diverged, conflict or stay on this host.

In Relationships, add `* ClaimRecord` below `* OpHeadRecord`.

### `01-domain-model.md` → Lifecycle: workspace lease and partition fencing (Add)

Append to **Lease marks**:

> The same file keeps one mark for each `SliceRoot`: its `seq`, `updated_at` and `root_snapshot`. The order, the refusal and the time of saving are those of lease marks, with `seq` in place of `epoch`. A root that is missing, refused or older than the mark does not need an operator while a host still has the data: a host with an unlimited grant and the newer mark merges its local copy into a new root, whose `seq` is one above both. It first checks that every chunk it names without uploading is still stored. A host without a mark creates a root only if the store has neither root. If it finds one that is refused, or a `coord` root without a `union-cas` root, it publishes no shared data and reports the reason, with the `--mark` values of its marks and the command that repairs it, [`kleya space recover <name> --shared`](../../spaces/specs/06-ipc-and-daemon.md#recovery).
>
> A root that replaces a missing or refused one, whether a host or `recover` writes it, sets `repaired_seq` to its own `seq`, and every later root repeats that value. A host whose last applied `seq` of the slice is lower discards its bases for that slice before it applies the root. What it has and the root lacks is then published again, and values that differ are merged as if both sides had changed them. Without this, a host would take the older values in a repaired root for deliberate changes.

### `01-domain-model.md` → Required query patterns (Modify)

Replace the row for `jj` operation heads with:

> | Reconcile `jj` operation heads | S3 `refs/op_heads/*.sealed` plus local changes not yet published; `AnnounceOpHeads` only starts the check | `repo/.jj/repo/op_heads/heads/` lookups |
> | List claims | S3 `LIST refs/claims/` + `GET` of changed records | `shared/claims/` lookups |

### `02-namespace-and-vcs.md` → Directory layout and slice routing (Modify)

In the directory tree, mark `.git/config`, `index/` and `workspace_store/` as host-local, except for what the table below publishes.

Replace the paragraph added by the durability change with:

> `kleya-spaced` publishes `ws/<ws>/`, except `LocalScratch` paths, and the shared areas `repo/`, `artifacts/` and `shared/`. Every host mounting the Space sees the same shared areas, usually within seconds if the hosts are connected and otherwise within about a minute. An area is unpublished while it holds a change that is not in the store, apart from the host-local files in the last row below; `kleya space status`, `ws release`, `unmount` and `kleya terminate` name it. Such a change is **pending** if this host will publish it once it is online and has a live grant with the same access. Otherwise it stays on this host, like a stash, or the work of a limited writer that leases no workspace, and status lists it under `unpublished`. Published repository content is an allow-list:
>
> | Path under `repo/` | Published | Merge rule |
> |---|---|---|
> | `.git/objects/`: loose objects, and `pack/pack-*` `.pack`, `.idx` and `.rev` files | Yes | Union; a pack and its index are taken from the same host |
> | `.git/refs/`, `.git/packed-refs`, `.git/HEAD` | Yes, as one effective ref set | Per ref, below; the stored value of a symbolic ref wins |
> | `.git/config`: `remote.<name>.url`, `pushurl` and `fetch`, `branch.<name>.remote` and `merge` | Yes, except URLs containing credentials | Per key; the stored value wins a conflict |
> | `.git/worktrees/<ws>/`, except `*.lock` and `config.worktree` | In the workspace's `linked_tree`; each host writes `gitdir` and `commondir` itself | Single writer |
> | `.jj/repo/store/`, `op_store/`, and the `type` file of every store, including `index/` and `submodule_store/` | Yes, with an unlimited grant | Union |
> | `.jj/repo/store/extra/heads/`, `op_heads/heads/` | Yes, with an unlimited grant | Set: every host's additions, minus heads a host replaced |
> | `.git/refs/stash` and its reflog | No; keeps the local store while a stash exists | None |
> | Everything else, including `.git/hooks/`, `.git/info/`, other reflogs and config keys, and the jj index | No; host-local and deleted with the local store | None |
>
> Temporary files, `*.lock` files, commit-graphs, multi-pack indexes and `objects/info/alternates` are never published. In a union, a file that is already stored stays as it is. `kleya-spaced` writes the managed Git config on each host itself, including the format version and the `relativeWorktrees` extension. A repository with `reftable` refs, SHA-256 objects or `objects/info/alternates`, or that is a partial or shallow clone, is not published and is reported as unpublished.
>
> **Who may change what.**
>
> | Data | Writer with an unlimited grant | Writer limited to workspaces |
> |---|---|---|
> | Git objects, including the commits `jj` makes | Shared | Contributed, and visible to every host in the same place |
> | Git refs | Merged into the shared refs | Branches appear on other hosts as `refs/remotes/space/<ws>/<branch>`; tags and other refs stay local; shared refs do not move |
> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/remotes/space/<ws>/head` |
> | `jj` operations and bookmarks | Shared | Bookmarks appear on other hosts like branches; operations only move with the workspace |
> | Repository config | Shared keys | Stays local |
> | `artifacts/` | Shared | Appear on other hosts under `artifacts/.ws/<ws>/`, which is read-only everywhere; replacing or removing a shared file returns `NFS3ERR_ROFS` |
> | `shared/claims/` | Create, and change or release any claim | Create, and change or release its own claims |
> | Rest of `shared/` | Read and write | Read-only: changes return `NFS3ERR_ROFS` |
>
> **Contributions.** A contribution holds the branches and `jj` bookmarks that the writer created or changed, the Git objects that these, `head` and the index need and the shared slices lack, its artifacts, and its unpublished `jj` operations. A writer with access to several workspaces contributes through the one it leases, or the first by name if it leases more. `space/<ws>/head` is the working-copy commit of a `jj` workspace, or else the commit checked out in the Git worktree, so work without a branch or bookmark is visible too. A branch named `head`, or below `head/`, is not contributed, and status names it.
>
> - **What other hosts take.** Only the parts named above, whatever else the snapshot holds. A limited holder does not see its own contribution under `space/<ws>/`. A contributed Git object becomes visible once the host has downloaded it and checked that its content matches its name, and the host builds pack indexes itself, because Git does not check this when it reads an object.
> - **Dependencies.** Published refs, `head` files and `jj` operations must not depend on another workspace's contribution, which can change at any time. A host therefore publishes the contributed objects that its own need along with them, or all that it has if it cannot tell which. Merging `space/<ws>/<branch>` into a shared branch is thus an ordinary Git merge on a host with an unlimited grant, and the contribution then drops what the shared slices already hold.
> - **Shared data on a limited host.** It applies shared `jj` operations and merges them with its own. It applies shared refs by the rules for Git below, but keeps its own value of a branch that it has changed until the shared branch contains it. Meanwhile the shared value appears at `refs/remotes/space-shared/<branch>`.
>
> **Moving a workspace.** The next holder keeps the contribution in its own snapshots of the workspace. If its grant is limited, it takes over the branches, bookmarks and `jj` operations as its own, except a branch of which it has another value. If its grant is unlimited, it does not, because it would then publish them as shared; it carries them unchanged, and drops a branch once a shared one contains it. If the checked-out branch does not have the value in `head` on the new host, the daemon detaches the worktree's `HEAD` at that commit, so that files, index and `HEAD` still agree. `jj` cannot open a workspace whose operations are missing. An unlimited holder of such a workspace continues in a new `jj` workspace started from `space/<ws>/head`, and status says so.
>
> A fenced host keeps its refs and objects, and contributes them again through the next workspace that it leases. The quarantine snapshot has them as well.
>
> If a new grant no longer covers shared data, unpublished commits and artifacts become contributions, and other unpublished changes stay local and are reported.

### `02-namespace-and-vcs.md` → Merging Nodes (Add)

Insert after Git (`git worktree`) mechanics:

> An agent that merges the work of limited agents, such as an orchestrator or a merge queue, runs on a Node attached with `--shared-write`, or on the owner's own machine. It fetches nothing: contributions are already present as `space/<ws>/<branch>` and `space/<ws>/head`. With `jj`, it runs `jj git import` first and then finds them as `<ws>/<branch>@space`. It merges them into a branch in its own workspace, and publication moves the shared branch.
>
> - **Give it a Node of its own.** Full access belongs to the Node, not to one process, so everything that uses the Space there has it.
> - **Do not build or test contributions there.** They come from agents with less access. Limited Nodes run them, and the merging agent acts on the results.
> - **Use one merging Node for each branch.** Two are safe, but diverging results are kept side by side and have to be reconciled.
> - **Renew the grant.** It expires like any other, after at most 30 days. `kleya space attach <name> --node <handle> --shared-write --grant-ttl-hours <hours>` renews it; only a holder of the root key can do so. Repeat the other options too, because every attach sets them anew: a grant without `--shared-write` takes full access away. `kleya node harness --space` leaves a live grant alone and does not renew it.
>
> An agent that only assigns or follows work needs no full access, unless it writes to `shared/` outside `claims/`.

### `02-namespace-and-vcs.md` → Jujutsu (`jj workspace`) mechanics (Modify)

In the list of paths that replicate as Slice 1 objects, remove `repo/.jj/repo/index/`; `jj` rebuilds it on each host. Append to the item on `op_heads/heads/`:

> Only a writer with an unlimited grant publishes these records. The daemon reads the bookmarks of a limited writer from `jj` itself, because `jj` does not export them to Git by itself in this layout.

### `02-namespace-and-vcs.md` → Git (`git worktree`) mechanics (Modify)

In the directory tree, remove "(git_lock.sealed on .lock)" from `refs/` and `packed-refs`. In invariant 3, "Stored Space objects" becomes "Stored snapshots, packlets and claims". Replace the first three sentences of invariant 4, up to "without overwriting the remote ref", with:

> 4. **Local ref locks, merged publication.** Git and `jj` lock and update refs on the local mount without waiting for the network, online or offline. Publication compares each ref with its *base*, the stored value that this host last applied to the ref or published from it. A stored value that was seen but not applied does not become the base, because the local value would then look like a newer change and undo it:
>
>    | Since the base | Result |
>    |---|---|
>    | Only this host changed it, including by a rewrite or deletion | Publish the local value |
>    | Only the store changed it | Apply the stored value locally |
>    | Both changed, and one commit contains the other | Keep the containing commit |
>    | Both changed and diverged | Keep the stored value; publish the local commit at `refs/heads/space-diverged/<branch>-<endpoint_short>` |
>
>    A deletion on one side and a move on the other count as diverged, and so do names that Git cannot hold together, such as `feat` and `feat/x`. Diverged refs outside `refs/heads/` go to `refs/space-diverged/<name>-<endpoint_short>`, except `refs/remotes/`, where the stored value stands.
>
>    `kleya-spaced` never moves a branch that is checked out, or being rebased, in a workspace leased by this host, because the files and index would no longer match it and the rebase would fail. The stored value appears at `refs/remotes/space-shared/<branch>` instead, and the user merges or rebases onto it. The next publication then succeeds, and the host removes its own `space-diverged` ref once the published branch contains it. `refs/remotes/space/` and `refs/remotes/space-shared/` belong to `kleya-spaced`, which overwrites other changes there, and are never published. They are separate because a workspace and a branch may have the same name.

The rest of invariant 4 continues to describe `refs/git_lock.sealed`, which garbage collection, `kleya space recover --ws` and the replacement of an old claim record hold.

### `02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> A file in `artifacts/` is published once it is renamed into place; `kleya space artifact publish` writes a temporary file and renames it. A file written directly to its final path stays local and is reported as unpublished. Replacing or deleting a shared artifact is published if the path still has the value this host last saw. Otherwise the stored version keeps the path and the local one is published at `<name>.conflict-<endpoint_short>`. Two versions with the same content are not a conflict. `kleya space artifact list` and `get` name a contributed artifact by its path, `.ws/<ws>/<key>`.
>
> **Coordination in `shared/`.** Outside `shared/claims/`, exclusive creation, `mkdir`, `link`, rename and removal are applied to the stored `coord` root before the call returns, so no two hosts succeed. The update changes nothing else in the root. Content of a renamed or linked file that is not stored yet is uploaded first. The other host gets the error it would get on a local disk, such as `NFS3ERR_EXIST` or `NFS3ERR_NOENT`. An operation that cannot finish within `CLAIM_TIMEOUT_SECONDS` returns `NFS3ERR_IO`. It may still have taken effect, so the daemon reads the root again before accepting another operation on that path. File contents are published in the background; if two hosts edit the same file, the version published second is kept at `<name>.conflict-<endpoint_short>`.
>
> **Claims.** `shared/claims/` is a flat directory in which every writer, limited or not, can claim a task by creating a file exclusively. Each file is one `ClaimRecord` and is not part of the `coord` slice. Its `workspace` is the one through which the host contributes, or, if it leases none, the first in its grant. A later change keeps it. Subdirectories, links, renames and names that are not a `ClaimName` return `NFS3ERR_PERM`, and content beyond `CLAIM_BYTES_MAX` returns `NFS3ERR_FBIG`. Modes and times are accepted and not stored.
>
> - **Create.** The record is written with `If-None-Match: "*"`, or with `If-Match` over one that no longer counts, before the call returns. One host wins and the others get `NFS3ERR_EXIST`. Creation fails with `NFS3ERR_IO` while the store cannot be reached, and with `NFS3ERR_DQUOT` at `CLAIMS_PER_WORKSPACE_MAX`. If a creation that failed did take effect, the daemon releases that claim when it next reaches the store, since nobody knows of it.
> - **Change and release.** Writes replace the content with `If-Match`. Removing the file writes `state = "released"`. A limited writer can do either only to a claim of a workspace in its grant, and otherwise gets `NFS3ERR_ACCES`. A writer with an unlimited grant can do so to any claim, for example after an agent has failed.
> - **Lapse.** A claim counts while it is `held` and its grant is live and not revoked, by the store's time. A record that cannot be verified does not count. The daemon signs its claims again when it receives a new grant. Work that outlasts a grant needs a new one before the old expires, or the task can be claimed by another agent.
> - **Expiry.** A claim that no longer counts disappears from the directory at once. `kleya space gc` deletes its record after `CLAIM_RETENTION_SECONDS`, and the name stays available throughout. A write over a record that is `CLAIM_REUSE_LOCK_SECONDS` old or older first takes `refs/git_lock.sealed`, so that a collection cannot delete the new claim in place of the old one, and reads the record back afterwards, as a [repair](../../spaces/specs/06-ipc-and-daemon.md#recovery) does. While a collection holds the lock, that write returns `NFS3ERR_JUKEBOX`, on which the client repeats it, and after `CLAIM_TIMEOUT_SECONDS` `NFS3ERR_IO`.
> - **Replacement by another workspace.** Daemons keep these rules, but an agent that uses its bucket access directly can overwrite another's claim with one of its own. Other hosts cannot tell this from a claim made after a release that they did not see, so they show what is stored. A daemon that finds its own claim replaced logs the author.

### `03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

In the table, remove the row for `refs/git_refs.snap`, change the requirement for `OpHeadRecord` to "Writer with empty `workspaces`", add "Must also pass the host's mark" to `SliceRoot`, and add:

> | `ClaimRecord` | `claimed_at` | Writer for `workspace`, or with empty `workspaces` if it is `null`. Whether it counts is decided separately (see [`02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md)) |

Append to **Garbage collection** there:

> A `ClaimRecord` is the exception: one that fails does not count as a claim and stops nothing.

### `03-sparse-storage-and-s3.md` → Flush (Modify)

In the text added by the durability change, replace "in the part of `ws/<ws>/` that a snapshot contains" with "in what a snapshot of the workspace contains, in `ws/<ws>/` or in `linked_tree`", and "A flush whose tree equals the last confirmed one" with "A flush whose trees equal the last confirmed ones". Replace the last sentence of the section, on future writers of `roots/*.sealed` and `refs/git_refs.snap`, with:

> A writer of `roots/*.sealed` follows the same steps, as described in [Shared slice publication](../../spaces/specs/03-sparse-storage-and-s3.md#shared-slice-publication).

### `03-sparse-storage-and-s3.md` → Shared slice publication (Add)

Insert after Extent reclamation:

> Shared data publishes once per Space, on the same schedule as a workspace flush. A workspace flush publishes any pending shared data first. For a writer limited to workspaces, a change that belongs in a contribution is an edit of the workspace that carries it.
>
> **Publish.** One `redb` read transaction captures workspaces, refs and object names together. Git and `jj` write objects first and replace refs, `HEAD` and the index by renaming, so every captured ref has its objects. The order is:
>
> 1. New chunks, then the `union-cas` snapshot and root.
> 2. The `coord` snapshot and root.
> 3. The workspace snapshots, with their contributions, and their leases.
> 4. New `refs/op_heads/` records, then deletion of the ones they replace.
>
> A writer limited to workspaces performs only step 3.
>
> **Updating a root** follows the steps of [Flush](../../spaces/specs/03-sparse-storage-and-s3.md#flush), including the time limits, the confirmation and the marks. The daemon applies the stored objects, merges its changes into the current stored snapshot, uploads the result and writes the root with `If-Match` and `seq + 1`, or with `If-None-Match: "*"` and `seq = 1` if there is none. `parent_snapshot` names the snapshot being replaced, whichever host wrote it, so that a host still hydrating that one can finish. The carry set is the chunks of the root being replaced and those uploaded by this publication. On `412` it merges again with the new root and uploads every chunk that has left the carry set, up to `SLICE_CAS_ATTEMPTS_MAX` times with jittered delay. Merging reads directory metadata and downloads file contents only for such chunks.
>
> If shared publication fails, or a contribution cannot be built, workspace files still flush, so a repository problem cannot stop edits being saved. The snapshot then keeps the `linked_tree` of the last confirmed one, and status reports the failure.
>
> **Apply.** A host reads in the opposite order (op heads, claims, leases with their contributions, `coord`, `union-cas`) and applies objects first, then refs and other names, then op heads, so nothing refers to an object that is not yet visible. Contents hydrate on demand, except contributed Git objects, which download in the background and never delay a read. A ref or `jj` operation head whose object is missing is not applied and is reported. It checks on mount, on attach, on a peer announcement and every `SHARED_POLL_SECONDS`, and downloads only records whose ETag has changed. Every record is judged by [Authority of stored records](../../spaces/specs/03-sparse-storage-and-s3.md#authority-of-stored-records); a host keeps what it last applied from a record that is now missing or refused. The daemon takes Git's own `.lock` files while changing refs, and leaves a locked ref for the next pass.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Add `refs/claims/<claim_mac>.sealed`, a `SealedEnvelope<ClaimRecord>` written with `If-None-Match "*"`, then `If-Match`. Its `<claim_mac>` is `blake3::keyed_hash(&k_name, b"claim\0" || name)` in hex. Add it to the control records that are sealed at rest, and `<name>` to the tokens that `k_name` hides.

### `03-sparse-storage-and-s3.md` → Garbage collection (Modify)

In step 2, a root is compared with this host's mark like a lease, and a `coord` root without a `union-cas` root counts as a missing record. Append a step:

> 7. List `refs/claims/`. Delete each record whose age at the GC start time has reached `CLAIM_RETENTION_SECONDS`, unless it is a claim that still counts. Age is the store's modification time, as for other objects. A record that cannot be read or verified is deleted by age alone and does not stop the collection, because a claim names no other object. The report gives the number of these records, and a dry run deletes none.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Remove)

Remove `refs/git_refs.snap` here and wherever else this page names it: the at-rest encryption list, the table of records, the rules for flushes and garbage collection, and the assumptions. The `coord` snapshot stores the effective ref set as one sorted file in `packed-refs` format, with symbolic refs such as `HEAD` as files beside it, because that format cannot hold them. In **Assumptions**, remove the statement that `roots/*.sealed` has no writer. In **Snapshot commit and garbage collection**, remove "a Git ref update" from what the Git lock excludes; [`06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) gives the same reason in a Decision about `recover`, which changes with it.

In Responsibilities, item 5, and in the assumption that only `kleya space gc` deletes objects, name snapshots, packlets and claims in place of all objects, because publication deletes the operation heads that it replaces. In item 4 of **Chunking, Packlets and at-rest encryption**, replace "offline ref/op journals" with "the base of each shared ref and path", which must survive a restart of the daemon.

### `04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Modify)

Append to the bullet on the operator workstation:

> The grant for the owner's own mount is not limited to workspaces. `--ws` names the workspace to attach and does not narrow it, because this machine can sign any grant.

In the bullet on remote Nodes, add `[--shared-write]` to both commands, make `--ws` repeatable for `attach`, remove "scoped to `<ws>` when provided", and append:

> A grant for a Node is limited to the workspaces named with `--ws`, the first of which is attached. Only `--shared-write` signs a grant that is not limited, with or without `--ws`. The same holds for `kleya launch --space` and `kleya node harness --space`, whose `--ws` defaults to `main`. `kleya space attach` with neither is refused with `ConfigInvalid` (2), and the message names the workspaces that the Node says it holds. That list is never put into a grant by itself, because the Node could name more than it was given.
>
> **A live grant is kept.** `kleya node harness --space` first asks the daemon on the Node for its status. If the Space is mounted there and the grant in the reply is signed by the root key, is live and covers the request, `kleya` signs nothing. It attaches the workspace under that grant if the Node does not hold it, and says on stderr when the grant ends. A grant covers the request if it permits the workspace, is unlimited when `--shared-write` is given, and has the `site` given with `--site`. In every other case `kleya` signs a new grant for 24 hours, and names on stderr what a live one allowed and the new one does not.
>
> **What the limit does.** It decides which records other hosts accept. A limited member still holds the keys to read the whole Space, and its bucket access still lets it delete or overwrite objects. Work that must be kept apart from a Node belongs in another Space.

### `04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Add)

> `AnnounceSnapshot` and `AnnounceOpHeads` make the receiver check the store at once instead of at its next poll.

### `05-loopback-nfs-and-recovery.md` → Responsibilities (Modify)

In item 2, add `artifacts/.ws/`, and `shared/` outside `claims/` for a writer limited to workspaces, to what returns `NFS3ERR_ROFS`.

### `05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Modify)

In step 3, replace "Flush every leased workspace and confirm each commit" with:

> Publish pending shared changes, also if no workspace is leased, then flush every leased workspace, and confirm each commit. A failed publication counts as a failed flush

### `05-loopback-nfs-and-recovery.md` → Lease heartbeats and offline limits (Modify)

In the text added by the durability change, replace "Exclusive creates and renames in `shared/` fail closed" with:

> Exclusive creation, `mkdir`, `link`, rename and removal in `shared/`, and every change in `shared/claims/`, fail closed

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

In the `git commit` / branch move row, replace "ref delta `(ref, old_oid, new_oid)` appends to encrypted local ref journal" with "refs move locally and keep their base", and the recovery text with:

> Upload objects, then merge each ref as defined in [`02-namespace-and-vcs.md`](../../spaces/specs/02-namespace-and-vcs.md); diverged branches are kept at `refs/heads/space-diverged/<branch>-<endpoint_short>`

In the `artifacts/` row, replace the recovery text with:

> Upload chunks; commit the path if the stored one is absent, identical or unchanged since this host last saw it, else publish as `<name>.conflict-<endpoint_short>`

In the `jj` row, limit the publication of `refs/op_heads/` to a writer with an unlimited grant. In the `shared/` row, replace the operation with:

> `shared/` exclusive create, `mkdir`, `link`, rename or removal, and any change in `shared/claims/`

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Replace the synopsis of `attach` and add the text below it:

> ```text
> kleya space attach <name> --node <handle> (--ws <ws>... | --shared-write [--ws <ws>])
>                    [--mountpoint <path>] [--lease-mode strict|optimistic] [--grant-ttl-hours <hours>]
> ```
>
> `--shared-write` lets everything that uses the Space on that Node change shared branches, artifacts and files. `kleya space members` shows `shared-write` for a member with an unlimited grant, and `kleya space status` shows it for this host.
>
> A plain `unmount` publishes shared data before releasing workspaces, and the Space stays attached if that fails. It also publishes once before step 1 of the [teardown](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry), because `git` and `jj` can read the repository only through the mount. A ref that still needs an ancestry check after that counts as diverged, and a `jj` workspace keeps the `head` read before. `kleya space status` shows when shared data was last published and applied, the last error, this host's diverged refs and conflict copies, and what stays on this host, such as a stash, a tag of a limited writer or an unpublished artifact.

### `06-ipc-and-daemon.md` → Recovery (Modify)

In the synopsis of `recover`, add the alternative `--shared [--mark <slice>:<seq>:<updated_at>:<root_snapshot>]... [--accept-loss]`. In the plain check, add `refs/claims/` to what it does not check, and compare roots with this host's marks as leases are. After the text on `--ws`, add:

> **`kleya space recover <name> --shared`** repairs the `union-cas` and `coord` roots. A root fails for the same reasons as a lease. If both pass, nothing is changed and the command exits `0`. A mounted host with an unlimited grant and the data repairs a root by itself, so mount such a host first if there is one.
>
> The procedure is that of `--ws`: a plan, a question that defaults to no, the same plan made again under `refs/git_lock.sealed`, one write for each root with a condition on the object that the plan found, and a check afterwards. It differs in these points:
>
> - **Candidates.** For each failing root they are the marked snapshot, the one that the stored root names, and then every other stored snapshot of the slice, highest `seq` first, then latest `created_at`, then highest digest. The header must verify with an unlimited writer grant, under the same time limits. `--mark` can be given once for each slice.
> - **Both slices together.** Refs in `coord` need objects in `union-cas`. If the chosen `union-cas` snapshot is older than another that is known, only `coord` snapshots created before the oldest of those newer ones are candidates, also if the stored `coord` root passes. `union-cas` is written first.
> - **The new root.** Its `seq` is one above the highest of the mark, the stored root if it passes every rule except the marks and completeness, and the snapshots considered. It sets `repaired_seq`.
> - **What is lost.** The question lists lost files by their path in the mount. With `--accept-loss` they are left out, and an unreadable slice becomes empty. Refs whose objects are gone are then reported by each host and not applied. Contributions are not affected, because workspace snapshots hold them.

In **When files are lost**, add:

> Files in `linked_tree` are listed by their path in the mount, such as `repo/.git/objects/…`.

In step 1 for a copied bucket, replace "Repair each lease that it reports with `--ws`" with "Repair each lease that it reports with `--ws` and the roots with `--shared`".

### `06-launch-and-connect.md` → Terminate (Modify)

In the text added to step 2 by the durability change, replace "An unmount that leaves only unpublished `repo/`, `artifacts/` or `shared/` data confirms the Space." with:

> The same holds for a pending shared change. What the Node cannot publish, such as a stash or a tag of a limited writer, does not keep the Space from being confirmed.

### `02-cli-surface.md` → Subcommands (Modify)

In the `kleya launch` synopsis, add `[--shared-write]` after `[--ws WS]` in the Space group. With the `--site` of the [hydration change](2026-12-23-spaces_hydration.md), the group reads `[--space SPACE [--ws WS] [--shared-write] [--lease-mode strict|optimistic] [--site LABEL]]`. Without `--shared-write`, the grant is limited to `--ws`, which defaults to `main`. `--shared-write` without `--space` is a usage error. `kleya node harness --space` takes the same `[--ws WS] [--shared-write]` with the same default.

### `cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

In the row for the remote attach, replace the command with `kleya space attach SPACE --node HANDLE (--ws WS... | --shared-write [--ws WS])`.

### `cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

In the headings of the launch and attach workflows, add `[--shared-write]` after `--ws <ws>`.

### `08-testing.md` → Regression coverage (Add)

> - Verify shared publication with two daemons on one Space: a Git commit and a `jj` commit on one host are readable on the other; a workspace moved between hosts keeps its branch and staged changes; concurrent updates to one branch preserve both commits; a checked-out branch never moves under its workspace, and a stored value that is withheld for that reason is not undone by the next publication; concurrent `jj` operations merge; exactly one host succeeds in each atomic operation in `shared/`; and an interruption after every publication step leaves no published ref pointing to a missing object. Check that `kleya terminate` asks about a Node that restarted with a pending shared change, and only names a stash.
> - Verify contributions: commits by a writer limited to a workspace are readable on every host at `space/<ws>/<branch>`; work without a branch or bookmark is readable at `space/<ws>/head`; a branch and a workspace of the same name coexist; no sequence of its writes moves a shared Git ref or `jj` bookmark or replaces a shared artifact; a contributed object whose content does not match its name, and a contributed hook or config file, never reach another host's repository; a limited workspace in Git and in `jj` continues on another limited host with its branch, index and operations; an unlimited host that takes one over moves no shared ref; a branch merged from a contribution stays complete after the contribution is gone; and garbage collection keeps contributed objects while the lease names them.
> - Verify claims and access: one of many concurrent claimants wins; a claim lapses with its grant and after a revocation; a creation that fails leaves no claim behind; a limited writer cannot release another workspace's claim; an unlimited one can; `gc` deletes released, lapsed and unverifiable claims at 30 days and not one second before, keeps one that still counts, and never deletes a claim made over an old record while it runs; an `OpHeadRecord` with a limited grant is refused; `attach` without `--ws` or `--shared-write` signs nothing; `kleya node harness --space` without `--shared-write` signs a limited grant; and on a Node with a live grant that covers the request, it signs nothing and leaves expiry, full access, site and other workspaces as they are.
> - Verify the repair of shared roots: a missing, unverifiable, rolled-back or incomplete root is replaced by the newest complete snapshot; a `coord` snapshot newer than the lost `union-cas` one is not used; a host with newer refs publishes them again and none of its branches moves back, also if it first sees a later root; a changed plan writes nothing; and `gc` runs again afterwards.

---

## Type changes

`SnapshotHeader` and `SliceRoot` each gain an optional property, covered by their signatures. The `status` variant of `SpaceIpcResponse` gains an optional `grant`, present while the Space is attached. `WorkerRequest` and `WorkerResponse` gain the variants for `recover --shared`. `LeaseMarks` gains an optional property, `OpHeadRecord.workspace` may be `null`, and the `gc-report` variant of `WorkerResponse` gains a required count. `DurabilityStatus`, added by the durability change, gains a required `shared` property.

```json
{
  "$comment": "Fragment for 2026-12-23-spaces_shared_publication. Folds into spaces canonical-types.schema.json on merge.",
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "SnapshotHeader": {
      "$comment": "Add this property; allowed only when slice is leased-workspace.",
      "type": "object",
      "properties": {
        "linked_tree": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        }
      }
    },
    "SliceRoot": {
      "$comment": "Add this property.",
      "type": "object",
      "properties": {
        "repaired_seq": {
          "description": "seq of the newest root in this slice's history that replaced a missing or refused one.",
          "type": "integer",
          "minimum": 1
        }
      }
    },
    "SpaceIpcResponse": {
      "$comment": "Add this property to the status variant.",
      "type": "object",
      "properties": { "grant": { "$ref": "#/$defs/SpaceGrant" } }
    },
    "RootMarks": {
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "union-cas": { "$ref": "#/$defs/RootMark" },
        "coord": { "$ref": "#/$defs/RootMark" }
      }
    },
    "RootPlan": {
      "description": "Repair of one root. base_snapshot is null when the slice becomes empty or cannot be restored under the request. lost_digest is computed as in recover-plan.",
      "type": "object",
      "additionalProperties": false,
      "required": [
        "slice", "reason", "source", "base_snapshot", "base_seq", "base_created_at",
        "base_author", "lost_files", "lost_files_total", "lost_digest", "root_etag"
      ],
      "properties": {
        "slice": { "enum": ["union-cas", "coord"] },
        "reason": {
          "description": "older-objects: the root passes, but union-cas goes back behind it.",
          "enum": [
            "missing", "time", "multipart", "grant", "invalid", "rolled-back", "incomplete",
            "revoked", "older-objects"
          ]
        },
        "source": { "enum": ["mark", "store", "other", "empty", "none"] },
        "base_snapshot": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "base_seq": { "type": ["integer", "null"], "minimum": 1 },
        "base_created_at": { "type": ["integer", "null"], "minimum": 0 },
        "base_author": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
          ]
        },
        "lost_files": {
          "type": "array",
          "maxItems": 10000,
          "items": { "type": "string", "minLength": 1 }
        },
        "lost_files_total": { "type": "integer", "minimum": 0 },
        "lost_digest": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "root_etag": { "type": ["string", "null"], "minLength": 1 }
      }
    },
    "WorkerRequest": {
      "$comment": "Add this variant. The grant in authority is not limited to workspaces.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "authority", "marks", "accept_loss", "apply"],
          "properties": {
            "kind": { "const": "recover-roots" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "authority": { "$ref": "#/$defs/WorkerLockAuthority" },
            "marks": { "$ref": "#/$defs/RootMarks" },
            "accept_loss": { "type": "boolean" },
            "apply": {
              "description": "Null to make a plan. Otherwise the BLAKE3 digest of the canonical CBOR of the confirmed roots array; the worker writes only if its plan under the lock has the same digest.",
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            }
          }
        }
      ]
    },
    "RootMark": {
      "description": "Mark of one SliceRoot. 'Lease marks' gives the order, with seq in place of epoch.",
      "type": "object",
      "additionalProperties": false,
      "required": ["seq", "updated_at", "root_snapshot"],
      "properties": {
        "seq": { "type": "integer", "minimum": 1 },
        "updated_at": { "type": "integer", "minimum": 0 },
        "root_snapshot": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        }
      }
    },
    "LeaseMarks": {
      "$comment": "Add this property.",
      "type": "object",
      "properties": {
        "roots": { "$ref": "#/$defs/RootMarks" }
      }
    },
    "OpHeadRecord": {
      "$comment": "Replace this property.",
      "type": "object",
      "properties": {
        "workspace": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }] }
      }
    },
    "WorkerResponse": {
      "$comment": "Add these variants. Also add to the gc-report variant a required integer expired_claims, minimum 0.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "roots"],
          "properties": {
            "kind": { "const": "recover-roots-plan" },
            "roots": {
              "type": "array",
              "minItems": 1,
              "maxItems": 2,
              "items": { "$ref": "#/$defs/RootPlan" }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "roots"],
          "properties": {
            "kind": { "const": "roots-recovered" },
            "roots": { "$ref": "#/$defs/RootMarks" }
          }
        }
      ]
    },
    "ClaimName": { "type": "string", "pattern": "^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$" },
    "ClaimRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "space_id", "name", "workspace", "state", "content_b64", "claimed_at",
        "author_endpoint", "signer_public_key", "grant", "signature"
      ],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "name": { "$ref": "#/$defs/ClaimName" },
        "workspace": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }] },
        "state": { "enum": ["held", "released"] },
        "content_b64": { "type": "string", "maxLength": 5464 },
        "claimed_at": { "type": "integer", "minimum": 0 },
        "author_endpoint": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": { "$ref": "#/$defs/SpaceGrant" },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "SharedPublicationStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["state", "scope", "diverged_refs", "conflict_paths", "unpublished"],
      "properties": {
        "state": { "enum": ["clean", "pending", "publishing", "failing"] },
        "scope": { "enum": ["shared", "contribution"] },
        "last_published_at": { "type": "integer", "minimum": 0 },
        "last_applied_at": { "type": "integer", "minimum": 0 },
        "last_error": { "type": "string", "minLength": 1 },
        "diverged_refs": {
          "type": "array",
          "uniqueItems": true,
          "items": { "type": "string", "minLength": 1 }
        },
        "conflict_paths": {
          "type": "array",
          "uniqueItems": true,
          "items": { "type": "string", "minLength": 1 }
        },
        "unpublished": {
          "description": "Refs and paths that stay on this host.",
          "type": "array",
          "uniqueItems": true,
          "items": { "type": "string", "minLength": 1 }
        }
      }
    },
    "DurabilityStatus": {
      "$comment": "Add this property and make it required.",
      "type": "object",
      "required": ["shared"],
      "properties": {
        "shared": { "$ref": "#/$defs/SharedPublicationStatus" }
      }
    }
  }
}
```

---

## Implementation notes

This change needs steps 1 to 5 of [Durable Spaces edits](2026-12-23-spaces_durability.md#implementation-notes). It reuses the flush scheduler, single-transaction capture, streamed upload and carry sets.

It works without the rest of [the hydration change](2026-12-23-spaces_hydration.md#implementation-notes), but gains from two of its steps. Until step 7 connects hosts, no announcement arrives and the poll carries every change. Until step 2 serves RPCs concurrently, an operation in `shared/` that waits for the store holds up its NFS connection for up to `CLAIM_TIMEOUT_SECONDS`.

1. **Merge logic in `space-core`.** Write the union, set, three-way path and ref merges as pure functions with property tests. `replay_offline_git_refs` (`crates/space-core/src/leases.rs:1076`) already compares against a base; add the ancestry case, and store a base for each ref in place of the transitions. `OpHeadsReconciler` (`vcs.rs`) keeps removals forever, so derive the head set from the store plus unpublished local changes instead.
2. **Contributions.** Add `linked_tree` to capture, signing, hydration, garbage collection and `recover`. Apply the objects and refs of other workspaces, checking objects with `git index-pack` or by hashing. Find the contributed objects that a ref needs with `git rev-list --objects`. Read the working-copy commit and the bookmarks of a `jj` workspace with `--ignore-working-copy` and `--at-operation` for each head, because `jj` otherwise merges the heads and writes an operation, and under the restrictions described in step 3. This step already makes commits from every kind of host visible and involves no concurrent writers.
3. **Shared slices.** Publish and apply `union-cas` and `coord`, with their marks. `route_path` (`slices.rs`) sends everything outside `objects/` and `worktrees/` to `Coord`; add the allow-list there and default to host-local. Run ancestry checks with `git merge-base --is-ancestor` under the restrictions used by `read_commit_object` (`crates/space-daemon/src/records.rs`). Git reads through this daemon's own mount, so hold no inode or daemon lock while it runs. If the check fails, treat the refs as diverged. `build_attach_grant_request` (`crates/kleya-cli/src/space.rs:1038`) derives the limit from `--ws` alone, so `attach --node` and `kleya node harness --space` without it sign an unlimited grant. Add `--shared-write`, the refusal and the default for `harness`, and stop limiting the owner's own mount. `NodeCommand::Harness` (`crates/kleya-cli/src/node.rs`) calls `attach_remote_space` on every run; let it look at the live grant first. Ship `recover --shared` in this step, because it is the first to write roots: extend `crates/space-daemon/src/recover.rs` and `crates/kleya-cli/src/space/recover.rs`. `verify_op_head_record` (`crates/space-core/src/crypto/records.rs`) checks for the workspace; require an unlimited grant instead.
4. **Artifacts.** `run_space_artifact` (`space.rs:615`) copies straight to the final path, which never marks the file as published, and `list` shows only top-level names, so nested keys are missing. Fix both.
5. **Coordination in `shared/`.** Add claims first: they need no slice root and can ship before step 3. Then replace the `is_online` check in `check_write_allowed` (`crates/space-nfs/src/vfs.rs:652`) with the stored operation. That check covers only exclusive create and rename; add `mkdir`, `link` and removal.
6. **Announcements.** `record_control` (`crates/space-daemon/src/content.rs:242`) only logs a snapshot announcement, and takes the heads in `AnnounceOpHeads` from the peer; trigger an apply for both instead. Announce each confirmed root and each change of the op heads; today only a workspace flush announces.

Steps 1 and 2 fix the lost-commit problem and can ship alone; until step 3, a host with an unlimited grant contributes like a limited one. The kernel caches attributes for up to three seconds, so tests for remote changes must allow for that delay.

---

## What was built differently

- **Contributions.** Objects and packs over 10 MiB are fetched beside the passes. Contributions are otherwise applied one after another.
- **Listings (P3).** A snapshot of `union-cas` refers to parts that are written once.
- **`jj` (P1, P2).** 0.39.0 is required. Operations are applied in a fixed order, and only after `jj` has merged them in a copy of the repository.
- **Claims.** While a collection holds the Git lock, the reply is held back on every platform instead of `NFS3ERR_JUKEBOX`. There are further limits, such as 2,048 claims shown. A claim whose client never asks again is released after 120 seconds.
- **Operations in `shared/`.** Guarded creation, `symlink` and `rmdir` are decided by the store as well. On macOS, a program that loses gets `NFS3ERR_ACCES`, because Apple's client takes some of the correct answers for a repeated call and reports success.
- **Artifacts.** A file that was written directly to its path is not published, by limited hosts and others alike, and `kleya space status` names it.
- **Grants.** `kleya space attach --node` also says what a new grant takes away, and the Node stores the edits of workspaces that are left out before the grant takes effect.
- **Git configuration.** The managed settings are corrected in every existing repository, at each mount and with each look for contributions. The format of a repository stays if Git would refuse it afterwards, and a config without `core.repositoryformatversion`, such as an empty one, counts as lost and not as one whose settings were deleted.
- **Announcements.** They are sent in the background, so that no flush or publication waits for a peer. The session of a peer that has not taken one after 5 seconds ends, and so does one on which a message was cut off. Every announcement starts the look for contributions, shared slices and claims.
- **Snapshots in parts (P5).** The snapshot of a workspace is a small signed object that names [parts](../../spaces/specs/03-sparse-storage-and-s3.md#snapshots-in-parts). Other hosts read it and the parts of the contribution that are new to them, and never the list of the files. The signed digest covers the whole contribution, however it is divided. A snapshot says if it lacks its contribution, and other hosts then go on to show what they had. A contribution is limited to 128 MiB.
- **Slow peers.** If the peers have not sent a snapshot after 5 seconds, the bucket is asked as well. A peer that was slower than the bucket is then left out for 60 seconds. Snapshots of shared slices are read from the bucket only.

Reviews of the finished code found these faults, which this document did not foresee. They were corrected before release, each with a test unless noted:

- **Another repository in place of the shared one** (`rm -rf repo` and a new `git init`, an empty config, a lost `packed-refs`) looked like the deletion of every branch, setting and operation, and the other hosts followed. The bases now carry marks of the repository, and one with other marks is merged as if this host had never seen it. The correction of the managed settings first hid an empty config from this rule, and one with only a blank line or comments was not covered by it.
- **Damage of the local store** could be published as a deletion. It is now an error.
- **A workspace that changes all the time** never published its `jj` operations, and a branch that was held back was not applied once it was free.
- **A conflicting file that was written again** before it was moved aside stayed in place, or was copied with every pass.
- **A grant that becomes limited to workspaces** kept unpublished shared changes on the host for good. They are now published first. In the same way, a narrower grant left workspaces that it no longer covers marked as unstored.
- **Without a recent `jj`,** concurrent operations were applied without the trial. They now wait. This has no test.
- **A listing could name files** in `shared/claims/` or `artifacts/.ws/` of other hosts.

Two limits remain. Each creation, rename or removal in `shared/` takes time in proportion to the number of files there: 0.23 seconds with 10,000 files and 1.1 to 1.25 with 50,000, one at a time. And a narrower grant does not revoke the one that it replaces, which counts until it expires.

**Not tested:** claims and exclusive creation between two Macs, 10 hours of publications in one Space, and P5 with a machine of its own for each host and over real connections.

---

## Experiments

**Results** were added on 2026-12-25. *Shared machine* means a Linux server (x86_64, 32 or 64 cores, Amazon Linux 2023) on which other builds ran at the same time, so its times are upper limits rather than what a quiet machine gives. *Simulated* means a paused clock: the connection counts and the processor takes no time. Where the shipped rules differ from this document, the [canonical pages](../../spaces/README.md) apply.

Each experiment tests something that this change relies on and that nobody has measured. It states a premise, an objective that is either achieved or not, and what follows in each case. Run it before the step that it names. Then record the date, the environment and the measurements under it, and change the spec as the result requires. If a result falls between the cases, the objective is not achieved. **Basis** says where each threshold comes from: a *rule* that allows no failure, a *calculation* from the design, a *measurement*, or a *choice* about what users should accept. Change a threshold before its experiment runs, not after.

Latencies are judged at the 99th percentile, from at least 1,000 samples. Success rates are judged at 99 %: 300 passes without a failure show that with 95 % confidence. Measurements marked 2026-12-23 were made on one Apple laptop and on the history of this repository, so they show the order of magnitude and are repeated in the experiment.

[D6](2026-12-23-spaces_durability.md#d6-store-behavior-for-conditional-requests) and [H2](2026-12-23-spaces_hydration.md#h2-nfs3err_jukebox-in-the-client) also decide parts of this change.

### P1. `jj` data that is rebuilt

- **Before:** step 2, and again for each new `jj` version on Nodes.
- **Premise:** Commits that arrive only as Git objects keep their `jj` change IDs, `jj` rebuilds a missing index, and it works without a workspace path record.
- **Objective:** With the oldest and the newest `jj` version that Nodes use, all of 300 commits keep their change ID on a second host, and `jj log`, `jj new` and `jj squash` succeed there without an index and without the path record.
- **Basis:** Rule: these are fixed properties of a version, so one failure decides. 300 commits cover merges, empty commits and renames.
- **Method:** Copy only the allowed files between two repositories, run `jj git import` and compare. Repeat with commits made by plain `git`, which have no change ID.
- **Achieved:** Record the versions as supported.
- **Not achieved:** Require the oldest version that passes, and check it when a Space is attached. If none passes, contribute the missing file as well, checked like other contributed data.
- **Result:** **Achieved from `jj` 0.33.0.** On 2026-12-23 every minor version from 0.26 to 0.48 was tested with itself and in both directions with 0.48.0. From 0.30.0 on, all 300 commits kept their change ID; older versions do not write it into the commit. 0.30 to 0.32 fail without empty index directories. The 20 commits of plain Git had the same change ID on both hosts. The required minimum is 0.39.0, because older versions write an absolute path into a new workspace. It is checked before `jj` is used.

### P2. Concurrent `jj` operations

- **Before:** step 3.
- **Premise:** `jj` merges operation and table heads that were united by copying files, although its Git backend is not entirely lock-free.
- **Objective:** After 1,000 rounds in which two hosts each run 5 random `jj` operations before they exchange files, every commit and bookmark change is still present or shown as a conflict, no command fails, and `jj debug reindex` is never needed.
- **Basis:** Rule: no commit may be lost. 1,000 rounds limit the failure rate to about 0.3 %.
- **Method:** Drive two repositories with a random generator and copy files in random order, stopping between any two files. Compare with a model of the expected commits.
- **Achieved:** Publish operation heads as written.
- **Not achieved:** If only the order of files matters, fix that order in **Apply** and repeat. Otherwise publish `jj` operations from one host at a time, under `refs/git_lock.sealed`, and let the others import Git refs.
- **Result:** **Missed with files in random order, achieved in a fixed order, except for a fault of `jj`.** Tested on 2026-12-23. In random order, all 10 runs failed within a few rounds. When objects are copied first, then tables, table heads and operation heads, and additions before removals, about 4,900 rounds with 0.39 and 0.48 lost no commit, change or bookmark. That order is now part of **Apply**. `jj` itself can end with `graph has cycle` after two operations that rebase in opposite directions, also in one repository without any copying (11 of 300 random histories). So a merge of foreign operations is tried in a copy of the repository first, and they are set aside if `jj` fails.

### P3. Size of the shared listing

- **Before:** step 3.
- **Premise:** A snapshot that lists every shared file stays small enough to be written again for each update.
- **Objective:** For a repository with 100,000 files and 50,000 commits, after 10,000 further commits, half by `git` and half by `jj`, the `union-cas` and `coord` snapshots each stay below 16 MiB uncompressed, and publications have a 99th percentile of at most 10 seconds at 20 Mbit/s upstream.
- **Basis:** Calculation: 16 MiB is a quarter of the limit for a snapshot. Choice: 10 seconds, as in D1. An entry takes about 200 bytes, and an object of up to 512 bytes up to 684 more, so 10,000 commits with four small objects each add between 8 and 35 MB. Without packing, this objective **may fail**.
- **Method:** Generate the commits with the merge logic of step 1 and a local store. Record the size after every 1,000 commits.
- **Achieved:** Keep one listing for each slice, and warn in status at 32 MiB.
- **Not achieved:** Let the daemon of a host with an unlimited grant pack loose objects, and repeat. If that misses the objective, split listings by directory, together with the change that D1 may require, before step 3 ships.
- **Result:** **Size missed for `union-cas`, time achieved.** Measured on 2026-12-24 with 50,000 commits in packs and 10,000 further ones. With an inline limit of 1,024 bytes, `union-cas` passed 16 MiB at about 2,500 further commits and reached 61.9 MB; with 512 bytes it was about 3,500 and 46.1 MB. `coord` stayed at 17 KB. The listing is therefore split, by size and range of paths instead of by directory, into parts of at most 4 MiB, and only parts that change are uploaded. 1,000 publications then had a 99th percentile of 3.9 seconds, and of 13.4 seconds in an earlier run on the same machine under a load of 130 to 300. The daemon does not pack loose objects.

### P4. Several hosts that publish at once

- **Before:** release of step 3.
- **Premise:** `SLICE_CAS_ATTEMPTS_MAX` at 8 with jittered delay is enough for the number of hosts that a Space has.
- **Objective:** With 5 hosts with full access that each publish a commit every minute for 10 hours (3,000 publications), the 99th percentile is at most 4 attempts and 15 seconds, no publication needs more than 8 attempts, and no commit is lost.
- **Basis:** Measurement by simulation (2026-12-23), with attempts of 2 seconds: 5 hosts that each publish every minute need at most 3 attempts and 8 seconds at the 99th percentile. 10 hosts that publish every 10 seconds need 21 attempts, and 14 % of publications exceed 8. Only hosts with full access count, and most Spaces have one to three.
- **Method:** Run the daemons against a local store with a round trip of 50 ms. Then raise the rate and the number of hosts until the 99th percentile exceeds 8 attempts.
- **Achieved:** Keep the limit, and document the rate at which 8 attempts are no longer enough.
- **Not achieved:** Take a ticket before merging, so that hosts publish in turn, and repeat. If it still fails, document the number of hosts that works and recommend limited agents with one merging Node beyond it.
- **Result:** **Achieved.** On 2026-12-24, in ten Spaces with 5 hosts for an hour each instead of one Space for 10 hours, 2,858 publications needed 5 attempts at most. The 99th percentile of each run was 2 attempts and 7.1 to 14.1 seconds. No commit was lost. With 10 or 20 hosts and 40 to 60 publications a minute, 1 to 6 % gave up after 8 attempts and followed with the next pass. With 20 hosts that publish every 10 seconds, 14 % did. No commit was lost there either.

### P5. Cost of checking contributions

- **Before:** release of step 2.
- **Premise:** Downloading and checking every contributed Git object before Git can see it is affordable.
- **Objective:** With 10 agents that make 100 commits each in the repository of P3, commits without a file over 10 MiB are visible on another host within 75 seconds at the 99th percentile, and that host downloads at most twice the size of the new objects.
- **Basis:** Calculation for the time: 30 seconds until a flush starts under constant writes, 10 for the flush, 30 until the next poll and 5 for the download. Choice for the bytes.
- **Method:** Run limited daemons against a local store with 100 Mbit/s. Include one agent that adds a file of 500 MiB.
- **Achieved:** Check everything, as written.
- **Not achieved:** Check and show only objects that a contributed ref reaches, smallest commits first, and fetch objects above a size limit when a merge needs them.
- **Result:** **The time is achieved, except for commits on top of a large file in the same branch. The bytes are achieved in the runs with the large file, and missed for small commits alone.** Measured on 2026-12-25 with 10 agents that commit and one host that holds no workspace, in a repository with 100,000 files and 50,000 commits. All 11 hosts ran on one machine with 32 cores and nothing else on it. Each had its own processes, network namespace, kernel mount and connection, which was limited to 100 Mbit/s. The store was a real S3 bucket.
  - *Time:* the first runs missed the goal of 75 seconds with full checkouts, because each contribution came with the whole snapshot of its workspace, which lists every file. Snapshots were then [divided into parts](../../spaces/specs/03-sparse-storage-and-s3.md#snapshots-in-parts). The table has the 99th percentile for commits without the large file below them, on all other hosts and, in brackets, on the one without a workspace.

    | Files checked out by each agent | A commit every | Peers, so announcements | Before | With parts | Slowest with parts |
    |---|---|---|---|---|---|
    | 2,000 | 6 s | no | 44.2 s (44.4 s) | 43.9 s (43.3 s) | 73.7 s |
    | 2,000 | 6 s | yes | 17.4 s (17.9 s) | 14.5 s (13.6 s) | 22.5 s |
    | 100,000 | 6 s | no | 87.6 s (78.9 s) | 56.0 s (50.7 s) | 98.3 s |
    | 100,000 | 12 s | no | 75.0 s (72.9 s) | 48.0 s (46.6 s) | 50.7 s |
    | 100,000 | 12 s | yes | 85.8 s (77.9 s) | 17.9 s (17.2 s) | 27.3 s |

    The agents made 100 commits each at the higher rate and 50 at the lower. Each row is one run before and one after. No commit was lost.
  - *What was measured:* "with parts" is that change before its last corrections, which limit the size of a contribution and ask the bucket beside a peer that does not answer. Two rows were repeated with the merged change, one run each: 100,000 files and a commit every 6 seconds without peers gave 56.4 seconds (51.2, slowest 62.6), and a commit every 12 seconds with peers 17.7 seconds (17.0, slowest 26.7). "Before" also lacks the publication of shared slices, whose effect was not measured by itself.
  - *Locked refs:* the slowest commit of all took 98.3 seconds. A Git command had locked the refs of the receiving host, and the contribution was tried again only in the next round. A single commit can therefore take about 100 seconds.
  - *Memory:* the runs with 100,000 files had `MALLOC_ARENA_MAX=4` in the environment. The largest daemon then had 1.2 to 1.4 GB. In a run without it, before snapshots were divided, daemons grew to 5 to 6 GB within 15 minutes, because glibc keeps freed memory. The machine ran out of memory and the kernel ended two of the daemons, so that run is not in the table. Kleya now [sets this limit itself](../../spaces/specs/06-ipc-and-daemon.md#daemon-lifecycle-and-unmounted-worker-mode) when it starts the daemon on Linux.
  - *The large file* of 500 MiB, which one agent added in the runs with 2,000 files, took up to 162 seconds without peers. The commits on top of it in the same branch became visible after it, since Git cannot show them without it. They have no large file themselves, so the objective counts them, and with them it is missed: the 99th percentile with parts is then 119.1 seconds without peers (120.9) and 112.3 with them (105.9), and 1.5 to 1.7 % of the commits took longer than 75 seconds. At 100 Mbit/s, the file alone takes 42 seconds to upload and as long to download.
  - *Bytes:* in the runs with the large file, the host without a workspace received 1.08 times the size of the new objects without peers and 1.19 times with them, where the goal is 2. Most of that size is the large file. In the run with full checkouts, a commit every 12 seconds and no peers, it received 76 MB for 5.9 MB of new chunks, where it had been 2 GB before. The snapshots have 5.3 MB of that and the headers of packlets 29.4 MB. The rest is leases of 24 KB each, other records, requests and protocol.
  - *A busy machine (2026-12-24, no peers):* the 99th percentile was 326 seconds. After objects and packs over 10 MiB were moved beside the passes and packs already checked were remembered, it was 119.5 seconds, with 30 commits for each agent and a large file of 100 MiB.

### P6. Polling for changes

- **Before:** release of step 2.
- **Premise:** About five small requests every 30 seconds find every change soon enough.
- **Objective:** Without peers, a change on one host is visible on another within 75 seconds at the 99th percentile. An idle host makes at most 450,000 requests a month, with 20 workspaces and 1,000 claims in the Space.
- **Basis:** Calculation: the time is that of P5. Five requests every 30 seconds are 432,000 a month.
- **Method:** Count requests at a local store for one hour, idle and active, and scale up.
- **Achieved:** Keep `SHARED_POLL_SECONDS`.
- **Not achieved:** If requests grow with workspaces or claims, use one listing for each prefix and read only entries whose ETag has changed. If they are still too many, poll every 5 minutes while announcements arrive from peers.
- **Result:** **Achieved for an idle host.** On 2026-12-24, an idle host with one workspace, in a Space with 20 others and without peers, made 419 requests in an hour, about 306,000 a month. The look for claims was not in that build and adds about 88,000 by calculation. With one commit a minute elsewhere it was 655 an hour, or 478,000 a month. A host that holds 20 workspaces makes about 2.8 million, nearly all of them lease heartbeats. The time is that of P5.

### P7. Exclusive creation through the mount

- **Before:** release of claims in step 5.
- **Premise:** A normal exclusive create in a shell or program reaches the server as one, and neither client answers it from its cache.
- **Objective:** In 1,000 rounds with 10 claimants on two macOS and two Linux hosts, using `set -o noclobber` in a shell, `open` with `O_CREAT|O_EXCL`, and Python's `open(…, "x")`, no round has two winners and every round has one.
- **Basis:** Rule: a claim with two winners is worthless. 1,000 rounds limit the failure rate to about 0.3 %.
- **Method:** Record the RPCs. Let some claimants list the directory just before, so that the client has cached that the name is absent, and release and claim the same name again.
- **Achieved:** Document these three ways to claim.
- **Not achieved:** If a client answers from its cache, switch off attribute and name caching for `shared/claims/` where the mount allows it, and repeat. Otherwise add `kleya space claim`, which asks the daemon directly, and make the directory read-only.
- **Result:** **Achieved on Linux, not run between Macs.** On 2026-12-24, ten programs on five mounts of one Linux host claimed the same name in 1,000 rounds each over MinIO, AWS S3 and Cloudflare R2. Every round had exactly one winner. The same holds for exclusive creation, `mkdir` and `link` in the rest of `shared/`, in 1,000 rounds each on S3 and R2. The three ways to claim are documented. **Not run:** two macOS hosts. A small test of 20 rounds with three mounts passes with Apple's client on one machine.

### P8. Conflicts with `--vcs both`

- **Before:** release of step 3.
- **Premise:** A branch that diverges can be shown both as a conflicted `jj` bookmark and as a `space-diverged` ref without extra work for the user.
- **Objective:** In 300 conflicts, half resolved with `jj` and half with `git`, resolving one form removes the other on every host within two polls, and no resolved conflict comes back.
- **Basis:** Rule: the conflicts are scripted, so one that returns decides. The time is two polls.
- **Method:** Script the conflicts on two hosts with `--vcs both`, with one `jj git export` or `jj git import` where a user would run it.
- **Achieved:** Keep both forms.
- **Not achieved:** Do not write the `space-diverged` copy for a branch that is also a `jj` bookmark. The conflicted bookmark already keeps both commits.
- **Result:** **Rule achieved, premise only in part.** On 2026-12-24, 740 conflicts, 300 of them in one run, were resolved without one that stayed or came back. But "without extra work" does not hold for merging the `space-diverged` copy with `jj`: `jj git import` has to run first. Leaving out the copy, as the plan names, would not change that, so both forms were kept, and the documentation shows both ways.

---

## Merge plan

1. Merge after the durability change. Replace its statement that shared areas stay on one host, in the canonical pages and in the documentation listed above.
2. Apply each `Proposed changes` block and set each page's `**Date:**` to the merge date.
3. Remove the open question about `SliceRoot.seq` marks from [`01-domain-model.md`](../../spaces/specs/01-domain-model.md#assumptions-and-open-questions), which this change answers.
4. Correct the advice to repeat `kleya space attach <NAME> --node <HANDLE>` without `--ws` in [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) and [`docs/spaces.md`](../../../docs/spaces.md). If the hydration change has merged, keep its `--site` in the new synopsis of `kleya space attach`.
5. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json).
6. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
7. Move the entry in [`.specs/README.md`](../../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- Looking for changes every 30 seconds takes about five small requests, or some 430,000 a month for each attached host ([P6](#p6-polling-for-changes)).
- Commits that reach another host only as Git objects keep their `jj` change IDs, because `jj` writes these into the commit. `jj` rebuilds a missing index as long as `index/type` exists, and works without a workspace path record. All three hold for `jj` 0.48.0. [P1](#p1-jj-data-that-is-rebuilt) tests the versions installed on Nodes.
- `jj` merges several operation or table heads when it next loads the repository. Its documentation describes this design but warns that the Git backend is not entirely lock-free, and gives `jj debug reindex` as the recovery ([P2](#p2-concurrent-jj-operations)).

**Decisions**

- *Keep the rule for shared records.* **A limited writer contributes under its workspace's name instead of signing slice roots.** The limit then means what the operator expects: such an agent can offer commits and artifacts but cannot move shared branches or replace shared files. The cost is a merge on a host with an unlimited grant.
- *Full access is a flag.* **`--shared-write` replaces the effect of leaving out `--ws`.** Leaving out an option should not give more access. The record format does not change: an empty `workspaces` list still means unlimited.
- *Operations of limited writers stay local.* **Accept `OpHeadRecord` only from unlimited grants.** An operation can move any bookmark, and a host that exports bookmarks to Git would then move the shared branch. The contribution carries its operations only so that another limited host can continue the workspace. The cost is that a limited agent's operation log is not visible elsewhere.
- *Check contributed objects.* **Download and verify them before Git can see them.** Git returns an object with the wrong content without an error, and looks in packs before loose objects. A limited writer could otherwise replace a file in shared history under its own name. The cost is that contributions do not hydrate on demand.
- *Claims have their own records.* **One object for each claim instead of a change to the `coord` root.** Limited agents can then take part without being able to sign shared data, and claims do not contend for one object.
- *Claims coordinate; they do not protect.* **They keep cooperating agents from doing the same work twice.** An agent with bucket access can delete or overwrite a claim. An irreversible action needs its own safeguard.
- *Claims lapse with the grant.* **No separate expiry or heartbeat.** An agent whose Node is gone frees its tasks without an operator, at the latest when its grant ends.
- *Delete old claims in `gc`.* **Keep dead claims for 30 days and use the existing lock for reused names.** Grants last at most 30 days, so an older record is dead unless its holder has signed it again, which makes it new. The delay leaves a month in which to see who held a task. Conditional deletes would be simpler, but not every S3-compatible store has them, and a bucket lifecycle rule would delete a reused name without checking.
- *The operator renews full access.* **A merging Node stops when its grant expires, after at most 30 days.** Automatic renewal would need the root key on a machine that is always online.
- *Keep a live grant.* **`kleya node harness --space` signs a grant only if the Node has none that covers the request.** Starting an agent should not shorten the grant of a merging Node or take its full access away. The Node cannot gain from a false answer, because `kleya` checks the signature on the grant and gives nothing in return.
- *An operator can repair shared roots.* **Add `recover --shared` beside `--ws`.** Otherwise one damaged object would stop `gc` and shared publication for good once no host has the data.
- *Contributions travel in the workspace snapshot.* **No new record type.** The lease already gives them a single writer, authority, confirmation and protection from garbage collection.
- *No global ref lock.* **Update refs locally and merge when publishing, instead of taking `refs/git_lock.sealed`.** The lock would add several store requests to every commit and still need the merge path for offline work. One path behaves the same in both cases. The cost is that two hosts can both move a branch and learn of it seconds later.
- *Never move a checked-out branch.* **Show the stored value as `space-shared/<branch>`.** Moving it would make the next commit silently undo the other host's work.
- *Allow-list repository files.* **Hooks and most config stay on the host.** Both can run commands, so publishing them would let a writer execute code on every other host. Users who want hooks everywhere can set `core.hooksPath` in each host's own Git config.
- *The stored version wins conflicts.* **The host that publishes second keeps its version under another name.** This extends the existing `space-diverged` and `.conflict-` rules.
- *Files before history.* **A shared publication failure does not block workspace flushes.** Saving edits matters more than keeping the repository view complete.

**Open questions**

- Does exclusive creation have one winner between two macOS hosts ([P7](#p7-exclusive-creation-through-the-mount))?
- Should a contribution be tried again sooner if a Git command had locked the refs ([P5](#p5-cost-of-checking-contributions))?
- Can small commits cost other hosts less? They still receive many times the size of the new objects, mostly because they read the header of every packlet, also of those that hold only files of workspaces ([P5](#p5-cost-of-checking-contributions)).
