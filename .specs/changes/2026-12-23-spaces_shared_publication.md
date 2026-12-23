# Change: Publish shared Spaces data between hosts

**Status:** Proposed · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

`kleya-spaced` will store the Git and Jujutsu repository, `artifacts/` and `shared/` in the bucket and apply other hosts' changes to them, so a commit made in one workspace is available in every mounted copy of the Space. Writers with access to the whole Space update the shared slices directly. Writers limited to a workspace publish the same kinds of data under that workspace's name. Conflicting updates are kept side by side, never dropped.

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
| [`01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add publication limits and root marks; extend `SnapshotHeader` and `DurabilityStatus`; narrow `GitRefLock` |
| [`02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Define what is published in `repo/` and where contributions appear; replace global Git ref locks with a merge rule; make `shared/` claims atomic |
| [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add the publish and apply procedures; remove `refs/git_refs.snap` |
| [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Sign an unlimited grant for the owner's own mount; act on announcements |
| [`05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Update the outage matrix |
| [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Publish on unmount; report shared state and conflicts |
| [`08-testing.md`](../08-testing.md) | Add two-host coverage |
| [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/spaces.md`](../../docs/spaces.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `01-domain-model.md` → Identifiers and named limits (Add)

> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `SHARED_POLL_SECONDS` | `30` | Interval for checking the store for other hosts' changes |
> | `SLICE_CAS_ATTEMPTS_MAX` | `8` | Merge-and-retry attempts in one publication before backing off |
> | `CLAIM_TIMEOUT_SECONDS` | `10` | Limit on one coordinated operation in `shared/` |

### `01-domain-model.md` → Entities (Modify)

Append to the `SnapshotHeader` entry:

> A `leased-workspace` snapshot may carry `linked_tree`, the digest of a directory that belongs to the workspace but lies outside `ws/<ws>/`. Its `worktree/` holds `repo/.git/worktrees/<ws>/`, so the workspace's branch, index and per-worktree refs move with its files. Its `repo/` and `artifacts/` hold the **contribution** of a writer whose grant is limited to workspaces.

In the `GitRefLock` entry, replace "held during `.git/refs` updates and garbage collection" with "held during garbage collection and repair".

### `01-domain-model.md` → Lifecycle: workspace lease and partition fencing (Add)

Append to **Lease marks**:

> The same file keeps one mark for each `SliceRoot`: its `seq`, `updated_at` and `root_snapshot`. The order, the refusal and the time of saving are those of lease marks, with `seq` in place of `epoch`. A root that is missing, refused or older than the mark does not need an operator while a host still has the data: a host with an unlimited grant and the newer mark merges its local copy into a new root, whose `seq` is one above both. It first checks that every chunk it names without uploading is still stored.

### `02-namespace-and-vcs.md` → Directory layout and slice routing (Modify)

Replace the paragraph added by the durability change with:

> Every host mounting the Space sees the same `repo/`, `artifacts/` and `shared/`, normally within seconds. Published repository content is an allow-list:
>
> | Path under `repo/` | Published | Merge rule |
> |---|---|---|
> | `.git/objects/`: loose objects, and `pack/pack-*` `.pack`, `.idx` and `.rev` files | Yes | Union; a pack and its index are taken from the same host |
> | `.git/refs/`, `.git/packed-refs`, `.git/HEAD` | Yes, as one effective ref set | Per ref, below |
> | `.git/config`: `remote.<name>.url`, `pushurl` and `fetch`, `branch.<name>.remote` and `merge` | Yes, except URLs containing credentials | Per key; the stored value wins a conflict |
> | `.git/worktrees/<ws>/`, except `*.lock` | In the workspace's `linked_tree` | Single writer |
> | `.jj/repo/store/`, `op_store/`, and each store's `type` file | Yes | Union |
> | `.jj/repo/store/extra/heads/`, `op_heads/heads/` | Yes | Set: every host's additions, minus heads a host replaced |
> | `.git/refs/stash` and its reflog | No; keeps the local store while a stash exists | None |
> | Everything else, including `.git/hooks/`, `.git/info/`, other reflogs and config keys, and the jj index | No; host-local and deleted with the local store | None |
>
> Temporary files, `*.lock` files, commit-graphs, multi-pack indexes and `objects/info/alternates` are never published.
>
> **Who may change what.**
>
> | Data | Writer with an unlimited grant | Writer limited to workspaces |
> |---|---|---|
> | Git and `jj` objects | Shared | Contributed, and visible to every host in the same place |
> | Git refs | Merged into the shared refs | Appear on other hosts as `refs/remotes/space/<ws>/<name>`; shared refs do not move |
> | `jj` operation heads | Shared | Shared, because an `OpHeadRecord` is authorized by workspace |
> | Repository config | Shared keys | Stays local |
> | `artifacts/` | Shared | Appear on other hosts under `artifacts/.ws/<ws>/`; shared files cannot be replaced |
> | `shared/` | Read and write | Read-only: changes return `NFS3ERR_ROFS` |
>
> A writer with access to several workspaces contributes through the one it leases, or the first by name if it leases more. Merging `space/<ws>/<branch>` into a shared branch is an ordinary Git merge on a host with an unlimited grant. It publishes the objects as shared data too, and the contribution then drops what the shared slices already hold.

### `02-namespace-and-vcs.md` → Git (`git worktree`) mechanics (Modify)

In the directory tree, remove "(git_lock.sealed on .lock)" from `refs/` and `packed-refs`. Replace the first three sentences of invariant 4, up to "without overwriting the remote ref", with:

> 4. **Local ref locks, merged publication.** Git and `jj` lock and update refs on the local mount without waiting for the network, online or offline. Publication compares each ref with the value this host last saw in the store (its *base*):
>
>    | Since the base | Result |
>    |---|---|
>    | Only this host changed it, including by a rewrite or deletion | Publish the local value |
>    | Only the store changed it | Apply the stored value locally |
>    | Both changed, and one commit contains the other | Keep the containing commit |
>    | Both changed and diverged | Keep the stored value; publish the local commit at `refs/heads/space-diverged/<branch>-<endpoint_short>` |
>
>    Diverged refs outside `refs/heads/` go to `refs/space-diverged/<name>-<endpoint_short>`, except `refs/remotes/`, where the stored value stands.
>
>    `kleya-spaced` never moves a branch that is checked out in a workspace leased by this host, because the files and index would no longer match it. The stored value appears at `refs/remotes/space/<branch>` instead, and the user merges or rebases onto it. The next publication then succeeds, and the host removes its own `space-diverged` ref once the published branch contains it. `refs/remotes/space/` is written only by `kleya-spaced` and is never published.

The rest of invariant 4 continues to describe `refs/git_lock.sealed`, which garbage collection and `kleya space recover --ws` hold.

### `02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> A file in `artifacts/` is published once it is renamed into place; `kleya space artifact publish` writes a temporary file and renames it. A file written directly to its final path stays local and is reported as unpublished. Replacing or deleting a shared artifact is published if the path still has the value this host last saw. Otherwise the stored version keeps the path and the local one is published at `<name>.conflict-<endpoint_short>`. `kleya space artifact list` and `get` name a contributed artifact as `<ws>:<key>`.
>
> **Coordination in `shared/`.** Exclusive creation, `mkdir`, `link`, rename and removal are applied to the stored `coord` root before the call returns, so exactly one host wins a claim. The loser gets the error it would get on a local disk, such as `NFS3ERR_EXIST` or `NFS3ERR_NOENT`. An operation that cannot finish within `CLAIM_TIMEOUT_SECONDS` returns `NFS3ERR_IO`. It may still have taken effect, so the daemon reads the root again before accepting another operation on that path. File contents are published in the background; if two hosts edit the same file, the later one is kept at `<name>.conflict-<endpoint_short>`.

### `03-sparse-storage-and-s3.md` → Shared slice publication (Add)

Insert after Extent reclamation:

> Shared data publishes once per Space, on the same schedule as a workspace flush. A workspace flush publishes any pending shared data first.
>
> **Publish.** One `redb` read transaction captures workspaces, refs and object names together, so every captured ref has its objects. The order is:
>
> 1. New chunks, then the `union-cas` snapshot and root.
> 2. The `coord` snapshot and root.
> 3. The workspace snapshots, with their contributions, and their leases.
> 4. New `refs/op_heads/` records, then deletion of the ones they replace.
>
> A writer limited to workspaces skips steps 1 and 2.
>
> **Updating a root** follows the steps of [Flush](#flush), including the time limits, the confirmation and the marks. The daemon merges its changes into the current stored snapshot, uploads the result and writes the root with `If-Match` and `seq + 1`. The carry set is the chunks of the root being replaced and those uploaded by this publication. On `412` it merges again with the new root and uploads every chunk that has left the carry set, up to `SLICE_CAS_ATTEMPTS_MAX` times with jittered delay. Merging reads directory metadata and downloads file contents only for such chunks.
>
> If shared publication fails, workspace files still flush, so a repository problem cannot stop edits being saved. The snapshot then keeps the `linked_tree` of the last confirmed one, and status reports the failure.
>
> **Apply.** A host reads in the opposite order (op heads, leases with their contributions, `coord`, `union-cas`) and applies objects first, then refs and other names, then op heads, so nothing refers to an object that is not yet visible. Contents hydrate on demand. It checks on mount, on attach, on a peer announcement and every `SHARED_POLL_SECONDS`, and downloads only records whose ETag has changed. Every record is judged by [Authority of stored records](#authority-of-stored-records); a workspace whose lease is refused contributes nothing. The daemon takes Git's own `.lock` files while changing refs, and leaves a locked ref for the next pass.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Remove)

Remove `refs/git_refs.snap` here and wherever else this page names it: the at-rest encryption list, the table of records, the rules for flushes and garbage collection, and the assumptions. The `coord` snapshot stores the effective ref set as one sorted file in `packed-refs` format. In **Assumptions**, remove the statement that `roots/*.sealed` has no writer. In **Snapshot commit and garbage collection**, remove "a Git ref update" from what the Git lock excludes; [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) gives the same reason in a Decision about `recover`, which changes with it.

### `04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Modify)

Append to the bullet on the operator workstation:

> The grant for the owner's own mount is not limited to workspaces. `--ws` names the workspace to attach and does not narrow it, because this machine can sign any grant.

### `04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Add)

> `AnnounceSnapshot` and `AnnounceOpHeads` make the receiver check the store at once instead of at its next poll.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

Replace the recovery text for `git commit` / branch move with:

> Upload objects, then merge each ref as defined in [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md); diverged branches are kept at `refs/heads/space-diverged/<branch>-<endpoint_short>`

In the `shared/` row, replace the operation with:

> `shared/` exclusive create, `mkdir`, `link`, rename or removal

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> A plain `unmount` publishes shared data before releasing workspaces, and stays attached if that fails. `kleya space status` shows when shared data was last published and applied, the last error, this host's diverged refs and conflict copies, and any stash or unpublished artifact keeping the local store.

### `08-testing.md` → Regression coverage (Add)

> - Verify shared publication with two daemons on one Space: a Git commit and a `jj` commit on one host are readable on the other; a workspace moved between hosts keeps its branch and staged changes; concurrent updates to one branch preserve both commits; a checked-out branch never moves under its workspace; concurrent `jj` operations merge; exactly one host wins each kind of `shared/` claim; and an interruption after every publication step leaves no published ref pointing to a missing object.
> - Verify contributions: commits by a writer limited to a workspace are readable on every host at `space/<ws>/<branch>`; no sequence of its writes moves a shared Git ref or replaces a shared artifact; and garbage collection keeps contributed objects while the lease names them.

---

## Type changes

`SnapshotHeader` gains an optional property, covered by its signature. `DurabilityStatus`, added by the durability change, gains a required `shared` property.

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
    "SharedPublicationStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["state", "scope", "diverged_refs", "conflict_paths"],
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

1. **Merge logic in `space-core`.** Write the union, set, three-way path and ref merges as pure functions with property tests. `replay_offline_git_refs` (`crates/space-core/src/leases.rs:1076`) already compares against a base; add the ancestry case. `OpHeadsReconciler` (`vcs.rs`) keeps removals forever, so derive the head set from the store plus unpublished local changes instead.
2. **Contributions.** Add `linked_tree` to capture, signing, hydration, garbage collection and `recover`. Apply the objects, refs and op heads of other workspaces. This step already makes commits from every kind of host visible and involves no concurrent writers.
3. **Shared slices.** Publish and apply `union-cas` and `coord`, with their marks. `route_path` (`slices.rs`) sends everything outside `objects/` and `worktrees/` to `Coord`; add the allow-list there and default to host-local. Run ancestry checks with `git merge-base --is-ancestor` under the restrictions used by `read_commit_object` (`crates/space-daemon/src/records.rs`). Git reads through this daemon's own mount, so hold no inode or daemon lock while it runs. If the check fails, treat the refs as diverged. `build_attach_grant_request` (`crates/kleya-cli/src/space.rs:1038`) limits every grant to `--ws`; stop doing so for the owner's own mount.
4. **Artifacts.** `run_space_artifact` (`space.rs:615`) copies straight to the final path, which never marks the file as published, and `list` shows only top-level names, so nested keys are missing. Fix both.
5. **`shared/` claims.** Replace the `is_online` check in `check_write_allowed` (`crates/space-nfs/src/vfs.rs:652`) with the stored operation. That check covers only exclusive create and rename; add `mkdir`, `link` and removal.
6. **Announcements.** `record_control` (`crates/space-daemon/src/content.rs:242`) only logs a snapshot announcement; trigger an apply instead.

Steps 1 and 2 fix the lost-commit problem and can ship alone; until step 3, a host with an unlimited grant contributes like a limited one. The kernel caches attributes for up to three seconds, so tests for remote changes must allow for that delay.

---

## Merge plan

1. Merge after the durability change. Replace its statement that shared areas stay on one host, in the canonical pages and in the documentation listed above.
2. Apply each `Proposed changes` block and set each page's `**Date:**` to the merge date.
3. Remove the open question about `SliceRoot.seq` marks from [`01-domain-model.md`](../spaces/specs/01-domain-model.md#assumptions-and-open-questions), which this change answers.
4. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json).
5. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
6. Move the entry in [`.specs/README.md`](../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- Repositories use Git's `files` ref format. `reftable` repositories are not published, and are reported as unpublished.
- `jj` rebuilds a missing index and tolerates a missing workspace path record. Test both against the `jj` version installed on Nodes before step 2 ships.
- `jj` merges several operation or table heads when it next loads the repository. Its documentation describes this design but warns that the Git backend is not entirely lock-free, and gives `jj debug reindex` as the recovery.

**Decisions**

- *Keep the rule for shared records.* **A limited writer contributes under its workspace's name instead of signing slice roots.** The limit then means what the operator expects: such an agent can offer commits and artifacts but cannot move shared branches or replace shared files. The cost is a merge on a host with an unlimited grant.
- *Contributions travel in the workspace snapshot.* **No new record type.** The lease already gives them a single writer, authority, confirmation and protection from garbage collection.
- *No global ref lock.* **Update refs locally and merge when publishing, instead of taking `refs/git_lock.sealed`.** The lock would add several store requests to every commit and still need the merge path for offline work. One path behaves the same in both cases. The cost is that two hosts can both move a branch and learn of it seconds later.
- *Never move a checked-out branch.* **Show the stored value as `space/<branch>`.** Moving it would make the next commit silently undo the other host's work.
- *Allow-list repository files.* **Hooks and most config stay on the host.** Both can run commands, so publishing them would let a writer execute code on every other host. Users who want hooks everywhere can set `core.hooksPath` in each host's own Git config.
- *The stored version wins conflicts.* **The host that publishes second keeps its version under another name.** This extends the existing `space-diverged` and `.conflict-` rules.
- *Files before history.* **A shared publication failure does not block workspace flushes.** Saving edits matters more than keeping the repository view complete.

**Open questions**

- A limited writer cannot claim anything in `shared/`, although claims are mainly for agents. Should `kleya space attach` and `kleya launch` offer a way to attach one workspace with an unlimited grant, or should the grant name `shared/` separately?
- `jj` operations are shared by every writer, so a limited writer can move `jj` bookmarks through the operation log. The log names the operation and `jj` can undo it. Is that acceptable, or should its operations stay separate until merged?
- Each root update rewrites a listing of every shared file, and a snapshot is limited to 64 MiB uncompressed. Loose objects and `jj`'s per-commit refs will grow it. Should the daemon pack objects itself, or should listings be split so that only changed directories upload? Measure with a large repository before step 3 ships.
- With `--vcs both`, a branch conflict can appear both as a conflicted `jj` bookmark and as a `space-diverged` ref. Should `jj`-managed branches skip the ref copy?
