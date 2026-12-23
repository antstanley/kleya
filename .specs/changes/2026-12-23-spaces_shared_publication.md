# Change: Publish shared Spaces data between hosts

**Status:** Proposed · **Date:** 2026-12-23 · **Owner:** Ant Stanley · **Target:** spaces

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
| [`01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add publication and claim limits, `ClaimRecord` and root marks; extend `SnapshotHeader` and `DurabilityStatus`; narrow `GitRefLock` |
| [`02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Define what is published in `repo/` and where contributions appear; replace global Git ref locks with a merge rule; make changes in `shared/` atomic; add claims and merging Nodes |
| [`03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add the publish and apply procedures and claim records; restrict `OpHeadRecord` to unlimited grants; remove `refs/git_refs.snap` |
| [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Define what a limited grant restricts; sign unlimited grants only for the owner's own mount and `--shared-write`; act on announcements |
| [`05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Update the outage matrix |
| [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `--shared-write`; publish on unmount; report shared state and conflicts |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--shared-write` to `kleya launch` |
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
> | `ClaimName` | `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$` | File name in `shared/claims/` |
> | `CLAIM_BYTES_MAX` | `4_096` | Content of one claim |
> | `CLAIMS_PER_WORKSPACE_MAX` | `64` | Claims that a daemon holds at once for one workspace |
> | `CLAIM_RETENTION_SECONDS` | `2_592_000` | Age (30 days) at which garbage collection deletes a claim that no longer counts |
> | `CLAIM_REUSE_LOCK_SECONDS` | `2_505_600` | Age (29 days) from which replacing a claim record needs the Git lock |

Append to the compile-time assertion list:

> `CLAIM_TIMEOUT_SECONDS < GIT_LOCK_TTL_SECONDS` and `CLAIM_REUSE_LOCK_SECONDS + GC_RETENTION_SECONDS <= CLAIM_RETENTION_SECONDS`.

### `01-domain-model.md` → Entities (Add)

> - **`ClaimRecord`** — member-signed record at `refs/claims/<claim_mac>.sealed` for one file in `shared/claims/`. It holds the `name`, the `workspace` that holds the claim (`null` for a host without one), `state` (`held` or `released`), `content_b64`, `claimed_at`, the author's endpoint and the grant.

### `01-domain-model.md` → Entities (Modify)

Append to the `SnapshotHeader` entry:

> A `leased-workspace` snapshot may carry `linked_tree`, the digest of a directory that belongs to the workspace but lies outside `ws/<ws>/`. Its `worktree/` holds `repo/.git/worktrees/<ws>/`, so the workspace's branch, index and per-worktree refs move with its files. Its `repo/` and `artifacts/` hold the **contribution** of a writer whose grant is limited to workspaces.

In the `GitRefLock` entry, replace "held during `.git/refs` updates and garbage collection" with "held during garbage collection and repair, and while an old claim record is replaced".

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
> | `.jj/repo/store/`, `op_store/`, and each store's `type` file | Yes, with an unlimited grant | Union |
> | `.jj/repo/store/extra/heads/`, `op_heads/heads/` | Yes, with an unlimited grant | Set: every host's additions, minus heads a host replaced |
> | `.git/refs/stash` and its reflog | No; keeps the local store while a stash exists | None |
> | Everything else, including `.git/hooks/`, `.git/info/`, other reflogs and config keys, and the jj index | No; host-local and deleted with the local store | None |
>
> Temporary files, `*.lock` files, commit-graphs, multi-pack indexes and `objects/info/alternates` are never published.
>
> **Who may change what.**
>
> | Data | Writer with an unlimited grant | Writer limited to workspaces |
> |---|---|---|
> | Git objects, including the commits `jj` makes | Shared | Contributed, and visible to every host in the same place |
> | Git refs | Merged into the shared refs | Appear on other hosts as `refs/remotes/space/<ws>/<name>`; shared refs do not move |
> | Current commit of the workspace | In `linked_tree` | Also appears on other hosts as `refs/remotes/space/<ws>/head` |
> | `jj` operations and bookmarks | Shared | Stay local; bookmarks appear on other hosts as Git refs, as above |
> | Repository config | Shared keys | Stays local |
> | `artifacts/` | Shared | Appear on other hosts under `artifacts/.ws/<ws>/`; shared files cannot be replaced |
> | `shared/claims/` | Create, and change or release any claim | Create, and change or release its own claims |
> | Rest of `shared/` | Read and write | Read-only: changes return `NFS3ERR_ROFS` |
>
> A writer with access to several workspaces contributes through the one it leases, or the first by name if it leases more. Merging `space/<ws>/<branch>` into a shared branch is an ordinary Git merge on a host with an unlimited grant. It publishes the objects as shared data too, and the contribution then drops what the shared slices already hold.
>
> `space/<ws>/head` is the commit checked out in a Git worktree, or the working-copy commit of a `jj` workspace, so work without a branch or bookmark is visible too. A branch named `head`, or below `head/`, is not contributed, and status names it. A limited host applies shared `jj` operations and merges them with its own, which never leave it. It also applies shared refs, but keeps its own value of a branch that it has changed; the shared value then appears at `refs/remotes/space-shared/<branch>`.
>
> If a new grant no longer covers shared data, unpublished commits and artifacts become contributions, and other unpublished changes stay local and are reported.

### `02-namespace-and-vcs.md` → Merging Nodes (Add)

Insert after Git (`git worktree`) mechanics:

> An agent that merges the work of limited agents, such as an orchestrator or a merge queue, runs on a Node attached with `--shared-write`, or on the owner's own machine. It fetches nothing: contributions are already present as `space/<ws>/<branch>` and `space/<ws>/head`. It merges them into a branch in its own workspace, and publication moves the shared branch.
>
> - **Give it a Node of its own.** Full access belongs to the Node, not to one process, so everything that uses the Space there has it.
> - **Do not build or test contributions there.** They come from agents with less access. Limited Nodes run them, and the merging agent acts on the results.
> - **Use one merging Node for each branch.** Two are safe, but diverging results are kept side by side and have to be reconciled.
> - **Renew the grant.** It expires like any other, after at most 30 days. `kleya space attach --shared-write --grant-ttl-hours <hours>` renews it; only a holder of the root key can do so.
>
> An agent that only assigns or follows work needs no full access, unless it writes to `shared/` outside `claims/`.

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
>    `kleya-spaced` never moves a branch that is checked out in a workspace leased by this host, because the files and index would no longer match it. The stored value appears at `refs/remotes/space-shared/<branch>` instead, and the user merges or rebases onto it. The next publication then succeeds, and the host removes its own `space-diverged` ref once the published branch contains it. `refs/remotes/space/` and `refs/remotes/space-shared/` are written only by `kleya-spaced` and are never published. They are separate because a workspace and a branch may have the same name.

The rest of invariant 4 continues to describe `refs/git_lock.sealed`, which garbage collection and `kleya space recover --ws` hold.

### `02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> A file in `artifacts/` is published once it is renamed into place; `kleya space artifact publish` writes a temporary file and renames it. A file written directly to its final path stays local and is reported as unpublished. Replacing or deleting a shared artifact is published if the path still has the value this host last saw. Otherwise the stored version keeps the path and the local one is published at `<name>.conflict-<endpoint_short>`. `kleya space artifact list` and `get` name a contributed artifact as `<ws>:<key>`.
>
> **Coordination in `shared/`.** Outside `shared/claims/`, exclusive creation, `mkdir`, `link`, rename and removal are applied to the stored `coord` root before the call returns, so exactly one host succeeds. The other gets the error it would get on a local disk, such as `NFS3ERR_EXIST` or `NFS3ERR_NOENT`. An operation that cannot finish within `CLAIM_TIMEOUT_SECONDS` returns `NFS3ERR_IO`. It may still have taken effect, so the daemon reads the root again before accepting another operation on that path. File contents are published in the background; if two hosts edit the same file, the later one is kept at `<name>.conflict-<endpoint_short>`.
>
> **Claims.** `shared/claims/` is a flat directory in which every writer, limited or not, can claim a task by creating a file exclusively. Each file is one `ClaimRecord` and is not part of the `coord` slice. Subdirectories, links, renames and names that are not a `ClaimName` return `NFS3ERR_PERM`.
>
> - **Create.** The record is written with `If-None-Match: "*"`, or with `If-Match` over one that no longer counts, before the call returns. One host wins and the others get `NFS3ERR_EXIST`. Creation fails with `NFS3ERR_IO` while the store cannot be reached, and with `NFS3ERR_DQUOT` at `CLAIMS_PER_WORKSPACE_MAX`.
> - **Change and release.** Writes replace the content with `If-Match`. Removing the file writes `state = "released"`. A limited writer can do either only to a claim of a workspace in its grant, and otherwise gets `NFS3ERR_ACCES`. A writer with an unlimited grant can do so to any claim, for example after an agent has failed.
> - **Lapse.** A claim counts while it is `held` and its grant is live and not revoked, by the store's time. The daemon signs its claims again when it receives a new grant. Work that outlasts a grant needs a new one before the old expires, or the task can be claimed by another agent.
> - **Expiry.** A claim that no longer counts disappears from the directory at once. `kleya space gc` deletes its record after `CLAIM_RETENTION_SECONDS`, and the name stays available throughout. A write over a record that is `CLAIM_REUSE_LOCK_SECONDS` old or older first takes `refs/git_lock.sealed`, so that a collection cannot delete the new claim in place of the old one. While a collection holds the lock, that write returns `NFS3ERR_JUKEBOX` and the client repeats it.
> - **Replacement by another workspace.** The signature of a limited writer is valid for its own workspace even on a record that overwrites another's claim. A host that has seen a claim which still counts therefore refuses such a replacement, keeps showing the first holder and logs the author. A host that never saw the first claim cannot tell.

### `03-sparse-storage-and-s3.md` → Authority of stored records (Modify)

In the table, remove the row for `refs/git_refs.snap`, change the requirement for `OpHeadRecord` to "Writer with empty `workspaces`", and add:

> | `ClaimRecord` | `claimed_at` | Writer for `workspace`, or with empty `workspaces` if it is `null`. Whether it counts is decided separately (see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md)) |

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
> A writer limited to workspaces performs only step 3.
>
> **Updating a root** follows the steps of [Flush](#flush), including the time limits, the confirmation and the marks. The daemon merges its changes into the current stored snapshot, uploads the result and writes the root with `If-Match` and `seq + 1`. The carry set is the chunks of the root being replaced and those uploaded by this publication. On `412` it merges again with the new root and uploads every chunk that has left the carry set, up to `SLICE_CAS_ATTEMPTS_MAX` times with jittered delay. Merging reads directory metadata and downloads file contents only for such chunks.
>
> If shared publication fails, workspace files still flush, so a repository problem cannot stop edits being saved. The snapshot then keeps the `linked_tree` of the last confirmed one, and status reports the failure.
>
> **Apply.** A host reads in the opposite order (op heads, claims, leases with their contributions, `coord`, `union-cas`) and applies objects first, then refs and other names, then op heads, so nothing refers to an object that is not yet visible. Contents hydrate on demand. It checks on mount, on attach, on a peer announcement and every `SHARED_POLL_SECONDS`, and downloads only records whose ETag has changed. Every record is judged by [Authority of stored records](#authority-of-stored-records); a workspace whose lease is refused contributes nothing. The daemon takes Git's own `.lock` files while changing refs, and leaves a locked ref for the next pass.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Add `refs/claims/<claim_mac>.sealed`, a `SealedEnvelope<ClaimRecord>` written with `If-None-Match "*"`, then `If-Match`. Its `<claim_mac>` is `blake3::keyed_hash(&k_name, b"claim\0" || name)` in hex. Add it to the control records that are sealed at rest.

### `03-sparse-storage-and-s3.md` → Garbage collection (Modify)

Append a step:

> 7. List `refs/claims/`. Delete each record whose age at the GC start time has reached `CLAIM_RETENTION_SECONDS`, unless it is a claim that still counts. Age is the store's modification time, as for other objects. A record that cannot be read or verified is deleted by age alone and does not stop the collection, because a claim names no other object.

### `03-sparse-storage-and-s3.md` → S3 prefix layout (Remove)

Remove `refs/git_refs.snap` here and wherever else this page names it: the at-rest encryption list, the table of records, the rules for flushes and garbage collection, and the assumptions. The `coord` snapshot stores the effective ref set as one sorted file in `packed-refs` format. In **Assumptions**, remove the statement that `roots/*.sealed` has no writer. In **Snapshot commit and garbage collection**, remove "a Git ref update" from what the Git lock excludes; [`06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) gives the same reason in a Decision about `recover`, which changes with it.

### `04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Modify)

Append to the bullet on the operator workstation:

> The grant for the owner's own mount is not limited to workspaces. `--ws` names the workspace to attach and does not narrow it, because this machine can sign any grant.

In the bullet on remote Nodes, add `[--shared-write]` to both commands, make `--ws` repeatable for `attach`, and append:

> A grant for a Node is limited to the workspaces named with `--ws`, the first of which is attached. Only `--shared-write` signs a grant that is not limited, with or without `--ws`. `kleya space attach` with neither is refused with `ConfigInvalid` (2), and the message names the workspaces that the Node says it holds. That list is never put into a grant by itself, because the Node could name more than it was given.
>
> **What the limit does.** It decides which records other hosts accept. A limited member still holds the keys to read the whole Space, and its bucket access still lets it delete or overwrite objects. Work that must be kept apart from a Node belongs in another Space.

### `04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Add)

> `AnnounceSnapshot` and `AnnounceOpHeads` make the receiver check the store at once instead of at its next poll.

### `05-loopback-nfs-and-recovery.md` → Partition degradation and recovery matrix (Modify)

Replace the recovery text for `git commit` / branch move with:

> Upload objects, then merge each ref as defined in [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md); diverged branches are kept at `refs/heads/space-diverged/<branch>-<endpoint_short>`

In the `shared/` row, replace the operation with:

> `shared/` exclusive create, `mkdir`, `link`, rename or removal

### `06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> ```text
> kleya space attach <name> --node <node> (--ws <ws>... | --shared-write [--ws <ws>])
>                    [--mountpoint <path>] [--lease-mode strict|optimistic] [--grant-ttl-hours <hours>]
> ```
>
> `--shared-write` lets everything that uses the Space on that Node change shared branches, artifacts and files. `kleya space members` shows `shared-write` for a member with an unlimited grant, and `kleya space status` shows it for this host.
>
> A plain `unmount` publishes shared data before releasing workspaces, and stays attached if that fails. `kleya space status` shows when shared data was last published and applied, the last error, this host's diverged refs and conflict copies, and any stash or unpublished artifact keeping the local store.

### `02-cli-surface.md` → Subcommands (Modify)

In the `kleya launch` synopsis, add `[--shared-write]` to the Space group. Without it, the grant is limited to `--ws`, which defaults to `main`. `--shared-write` without `--space` is a usage error.

### `08-testing.md` → Regression coverage (Add)

> - Verify shared publication with two daemons on one Space: a Git commit and a `jj` commit on one host are readable on the other; a workspace moved between hosts keeps its branch and staged changes; concurrent updates to one branch preserve both commits; a checked-out branch never moves under its workspace; concurrent `jj` operations merge; exactly one host succeeds in each atomic operation in `shared/`; and an interruption after every publication step leaves no published ref pointing to a missing object.
> - Verify contributions: commits by a writer limited to a workspace are readable on every host at `space/<ws>/<branch>`; work without a branch or bookmark is readable at `space/<ws>/head`; a branch and a workspace of the same name coexist; no sequence of its writes moves a shared Git ref or `jj` bookmark or replaces a shared artifact; and garbage collection keeps contributed objects while the lease names them.
> - Verify claims and access: one of many concurrent claimants wins; a claim lapses with its grant and after a revocation; a host refuses a limited writer's replacement of a claim that it has seen; a limited writer cannot release another workspace's claim; an unlimited one can; `gc` deletes released, lapsed and unverifiable claims at 30 days and not one second before, keeps one that still counts, and never deletes a claim made over an old record while it runs; an `OpHeadRecord` with a limited grant is refused; and `attach` without `--ws` or `--shared-write` signs nothing.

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
2. **Contributions.** Add `linked_tree` to capture, signing, hydration, garbage collection and `recover`. Apply the objects and refs of other workspaces. Read the working-copy commit of a `jj` workspace with `jj log --ignore-working-copy`, under the restrictions described in step 3. This step already makes commits from every kind of host visible and involves no concurrent writers.
3. **Shared slices.** Publish and apply `union-cas` and `coord`, with their marks. `route_path` (`slices.rs`) sends everything outside `objects/` and `worktrees/` to `Coord`; add the allow-list there and default to host-local. Run ancestry checks with `git merge-base --is-ancestor` under the restrictions used by `read_commit_object` (`crates/space-daemon/src/records.rs`). Git reads through this daemon's own mount, so hold no inode or daemon lock while it runs. If the check fails, treat the refs as diverged. `build_attach_grant_request` (`crates/kleya-cli/src/space.rs:1038`) derives the limit from `--ws` alone, so `attach --node` without it signs an unlimited grant. Add `--shared-write` and the refusal, and stop limiting the owner's own mount. `verify_op_head_record` (`crates/space-core/src/crypto/records.rs`) checks for the workspace; require an unlimited grant instead.
4. **Artifacts.** `run_space_artifact` (`space.rs:615`) copies straight to the final path, which never marks the file as published, and `list` shows only top-level names, so nested keys are missing. Fix both.
5. **Coordination in `shared/`.** Add claims first: they need no slice root and can ship before step 3. Then replace the `is_online` check in `check_write_allowed` (`crates/space-nfs/src/vfs.rs:652`) with the stored operation. That check covers only exclusive create and rename; add `mkdir`, `link` and removal.
6. **Announcements.** `record_control` (`crates/space-daemon/src/content.rs:242`) only logs a snapshot announcement; trigger an apply instead.

Steps 1 and 2 fix the lost-commit problem and can ship alone; until step 3, a host with an unlimited grant contributes like a limited one. The kernel caches attributes for up to three seconds, so tests for remote changes must allow for that delay.

---

## Merge plan

1. Merge after the durability change. Replace its statement that shared areas stay on one host, in the canonical pages and in the documentation listed above.
2. Apply each `Proposed changes` block and set each page's `**Date:**` to the merge date.
3. Remove the open question about `SliceRoot.seq` marks from [`01-domain-model.md`](../spaces/specs/01-domain-model.md#assumptions-and-open-questions), which this change answers.
4. Correct the advice to repeat `kleya space attach <NAME> --node <HANDLE>` without `--ws` in [`docs/troubleshooting.md`](../../docs/troubleshooting.md). If the hydration change has merged, combine its `--site` with the new synopses.
5. Fold the `Type changes` `$defs` into [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json).
6. Set `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, move this file to `.specs/changes/merged/` and fix its relative links.
7. Move the entry in [`.specs/README.md`](../README.md#change-specs) from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- Repositories use Git's `files` ref format. `reftable` repositories are not published, and are reported as unpublished.
- Commits that reach another host only as Git objects keep their `jj` change IDs if `jj` writes these into the commit. Test this with the same version of `jj`. Without it, a merged commit gets a new change ID.
- `jj` rebuilds a missing index and tolerates a missing workspace path record. Test both against the `jj` version installed on Nodes before step 2 ships.
- `jj` merges several operation or table heads when it next loads the repository. Its documentation describes this design but warns that the Git backend is not entirely lock-free, and gives `jj debug reindex` as the recovery.

**Decisions**

- *Keep the rule for shared records.* **A limited writer contributes under its workspace's name instead of signing slice roots.** The limit then means what the operator expects: such an agent can offer commits and artifacts but cannot move shared branches or replace shared files. The cost is a merge on a host with an unlimited grant.
- *Full access is a flag.* **`--shared-write` replaces the effect of leaving out `--ws`.** Leaving out an option should not give more access. The record format does not change: an empty `workspaces` list still means unlimited.
- *Operations of limited writers stay local.* **Accept `OpHeadRecord` only from unlimited grants.** An operation can move any bookmark, and a host that exports bookmarks to Git would then move the shared branch. The cost is that a limited agent's operation log is not visible elsewhere.
- *Claims have their own records.* **One object for each claim instead of a change to the `coord` root.** Limited agents can then take part without being able to sign shared data, and claims do not contend for one object.
- *Claims coordinate; they do not protect.* **They keep cooperating agents from doing the same work twice.** An agent with bucket access can delete a claim, or mislead a host that has not seen the first holder. An irreversible action needs its own safeguard.
- *Claims lapse with the grant.* **No separate expiry or heartbeat.** An agent whose Node is gone frees its tasks without an operator, at the latest when its grant ends.
- *Delete old claims in `gc`.* **Keep dead claims for 30 days and use the existing lock for reused names.** Grants last at most 30 days, so an older record is dead unless its holder has signed it again, which makes it new. The delay leaves a month in which to see who held a task. Conditional deletes would be simpler, but not every S3-compatible store has them, and a bucket lifecycle rule would delete a reused name without checking.
- *The operator renews full access.* **A merging Node stops when its grant expires, after at most 30 days.** Automatic renewal would need the root key on a machine that is always online.
- *Contributions travel in the workspace snapshot.* **No new record type.** The lease already gives them a single writer, authority, confirmation and protection from garbage collection.
- *No global ref lock.* **Update refs locally and merge when publishing, instead of taking `refs/git_lock.sealed`.** The lock would add several store requests to every commit and still need the merge path for offline work. One path behaves the same in both cases. The cost is that two hosts can both move a branch and learn of it seconds later.
- *Never move a checked-out branch.* **Show the stored value as `space-shared/<branch>`.** Moving it would make the next commit silently undo the other host's work.
- *Allow-list repository files.* **Hooks and most config stay on the host.** Both can run commands, so publishing them would let a writer execute code on every other host. Users who want hooks everywhere can set `core.hooksPath` in each host's own Git config.
- *The stored version wins conflicts.* **The host that publishes second keeps its version under another name.** This extends the existing `space-diverged` and `.conflict-` rules.
- *Files before history.* **A shared publication failure does not block workspace flushes.** Saving edits matters more than keeping the repository view complete.

**Open questions**

- Each root update rewrites a listing of every shared file, and a snapshot is limited to 64 MiB uncompressed. Loose objects and `jj`'s per-commit refs will grow it. Should the daemon pack objects itself, or should listings be split so that only changed directories upload? Measure with a large repository before step 3 ships.
- With `--vcs both`, a branch conflict can appear both as a conflicted `jj` bookmark and as a `space-diverged` ref. Should `jj`-managed branches skip the ref copy?
