# Change: Native Space checkpoints, rollback, autonomous agent proposals, and semantic IPC

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** spaces, cli, testing

Native Spaces will expose `jj`'s rollback, named bookmarks, 3-way Markdown merging, and first-class conflict resolution through semantic `kleya-spaced` IPC requests and `kleya space` subcommands — without exposing raw VCS commands, commit hashes, or conflict markers to end users. Background auto-checkpointing snapshots quiet workspace edits automatically, autonomous workspace-scoped Nodes write append-only proposals, and an unlimited Integrator merges or stages them cleanly.

---

## Motivation

`2026-12-27-native_space_storage.md` provides an embedded `jj-lib` engine over Kleya packlets, but non-technical users editing documents and Markdown wikis never run `jj` commands. Without a managed workflow layer, local file edits never become `jj` commits, autonomous event-driven Nodes have no structured way to submit low-risk auto-applied updates versus reviewable proposals, and concurrent offline edits between a human and an autonomous agent would either stall or leak raw `<<<<<<<` conflict markers into user documents.

This change defines the bookmark conventions (`live`, `checkpoint/*`, `proposal/*`), daemon-managed auto-checkpointing, the append-only agent policy and Integrator loop, first-class conflict surfacing without workspace quarantine, and the versioned `SpaceIpcRequest` / `SpaceIpcResponse` and CLI contract that both agents and OS desktop/mobile apps consume.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/11-native-workflows-and-ipc.md` | Bookmark namespaces, auto-checkpointing, append-only agent integration, conflict surfacing, and semantic IPC / CLI contract |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `CheckpointName`, `ProposalId`, `IntegrationMode`, `RollbackMode`, `ConflictResolution`, `CheckpointInfo`, `ProposalInfo`, `NativeConflict`, `HistoryEntry`, and workflow limits |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `checkpoint`, `history`, `rollback`, `proposal`, and `conflict` subcommands to `kleya space` |
| [`spaces/README.md`](../spaces/README.md) | Index `specs/11-native-workflows-and-ipc.md` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `checkpoint`, `history`, `rollback`, `proposal`, and `conflict` to `kleya space` subcommand lists and `--json` / confirmation output conventions |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add the five Native Space subcommands to the `Spaces (local)` row |
| [`08-testing.md`](../08-testing.md) | Add regression coverage for auto-checkpointing, append-only integration, rollback, and conflict resolution |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

Depends on [`2026-12-27-native_space_storage.md`](2026-12-27-native_space_storage.md). User documentation in the same delivery: `docs/spaces.md`, `docs/cli-reference.md`, and `skills/using-kleya/SKILL.md`.

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/spaces/specs/11-native-workflows-and-ipc.md` → new page (Add)

> # 11 — Native Space Workflows, Bookmarks, Rollback, and Semantic IPC
>
> **Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`10-native-spaces.md`](10-native-spaces.md), [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md), and [`06-ipc-and-daemon.md`](06-ipc-and-daemon.md).
>
> Native Spaces translate `jj`'s operation log, bookmarks, 3-way merges, and first-class conflict objects into productivity workflows — automatic saving, named checkpoints, one-step undo, reviewable agent proposals, and structured conflict cards — exposed over `caps/spaces/<space>.sock` and `kleya space` without requiring users to learn VCS concepts.
>
> ---
>
> ## Responsibilities
>
> 1. Partition `jj` bookmarks into three reserved semantic namespaces (`live`, `checkpoint/<name>`, `proposal/<ws>/<id>`).
> 2. Snapshot dirty local edits in a Native Space workspace automatically on quiet boundaries without user-invoked VCS commands.
> 3. Enforce an append-only commit policy for workspace-scoped autonomous Nodes and integrate their updates via an unlimited (`--shared-write`) Integrator.
> 4. Surface 3-way merge conflicts as structured `NativeConflict` records while keeping readable user files on disk.
> 5. Provide versioned `SpaceIpcRequest` / `SpaceIpcResponse` operations for checkpoints, history, rollback, proposals, and conflict resolution.
>
> ---
>
> ## Reserved bookmark namespaces
>
> Every Native Space organizes `NativeViewObject.bookmarks` under three namespaces. Direct creation of bookmarks outside these prefixes is rejected with `Validation` (`2`):
>
> | Bookmark pattern | Purpose | Who may mutate | Retention under `gc` |
> |---|---|---|---|
> | `live` | Canonical accepted state of the Space | Unlimited (`--shared-write`) hosts only | Always kept |
> | `checkpoint/<CheckpointName>` | User-pinned milestone (e.g. `checkpoint/before-q1-review`) | Unlimited writers; optional creation by workspace writers when explicitly permitted | Kept until deleted by the user |
> | `proposal/<WorkspaceName>/<ProposalId>` | Autonomous agent changeset awaiting review or auto-integration | Created by the owning workspace's Node (via `WorkspaceLease.native_op_id`); applied or discarded by unlimited hosts | Kept while `pending`; pruned once `applied` or `discarded` past `op_log_retention_days` |
>
> ---
>
> ## Automatic checkpointing
>
> Because users edit documents through ordinary apps (Finder, Obsidian, Word, or mobile editors) and never run `jj`, `kleya-spaced` snapshots dirty edits in each leased Native Space workspace automatically:
>
> 1. **Trigger:** After the workspace has been quiet for `NATIVE_CHECKPOINT_DEBOUNCE_SECONDS` (30 s), or once its oldest uncommitted edit reaches `NATIVE_CHECKPOINT_MAX_DELAY_SECONDS` (300 s), or immediately before an explicit `checkpoint`, `rollback`, `ws release`, or clean `unmount`.
> 2. **Snapshot:** `kleya-spaced` reads the workspace tree from a single `redb` read transaction (zero extra disk reads for already-flushed unchanged files), writes a `NativeCommitObject` onto the workspace's current tip with an auto-generated summary (e.g. `"Edited 2 files in projects/"`, bounded to `NATIVE_SUMMARY_CHARS_MAX`), signs it when `commit_signing` is enabled, and advances `WorkspaceLease.native_op_id` (or `live` and `refs/op_heads/` on an unlimited host).
> 3. **Coalescing:** Consecutive auto-checkpoints by the same workspace within `NATIVE_COALESCE_WINDOW_SECONDS` (600 s) that have no intervening named checkpoint, proposal merge, or external read may be squashed locally before upload only if they have not yet been published to S3. Once an operation reaches `refs/op_heads/` or `leases/`, it is never rewritten.
>
> ---
>
> ## Append-only agent policy and Integrator loop
>
> Autonomous Nodes (scheduled tasks, email triage handlers, background research agents) run with workspace-scoped grants (for example `ws/agent-email` or pooled `ws/worker-1..N`) and `strict` leases:
>
> ```text
>  Triggered Node (ws/agent-email, limited grant)
>    1. Claims event id in shared/claims/email-<msg-id> (If-None-Match "*")
>    2. Reads current `live` tree from .spack / peers
>    3. Writes triaged notes into ws/agent-email/, raw .eml/PDFs into artifacts/
>    4. Commits via space-jj (append-only on top of `live` — rebase refused)
>    5. Sets mode: auto-apply (low-risk) or proposal/<ws>/<id> (needs review)
>    6. Flushes .spack + WorkspaceLease.native_op_id; releases claim & lease
>                                │
>                                ▼
>  Integrator (unlimited --shared-write host: user's laptop or Integrator Node)
>    • Watches leases/ for new native_op_id
>    • Verifies SpaceGrant, CommitSigningCert, and append-only ancestry on `live`
>    • Auto-apply path: 3-way merges commit onto `live`, publishes OpHeadRecord
>    • Proposal path:   publishes `proposal/<ws>/<id>` bookmark for user approval
>    • Conflict path:   preserves readable user file + records NativeConflict
> ```
>
> - **No shared-history rewrite:** A workspace-scoped Native Space rejects operations that rewrite, squash, or rebase commits already reachable from `live`. Because autonomous Nodes only append commits on top of `live`, concurrent operations never trigger opposite-direction rebase failures during `jj` op-head merges.
> - **Integration policy (`IntegrationMode`):** Each workspace commit carries a structured trailer in `NativeOperationObject.description` (or IPC `proposal-submit` call) selecting `auto-apply` or `require-review`. The Integrator's policy allowlist (`auto_apply_paths`, e.g. `inbox/**`, `wiki/auto/**`) overrides an untrusted Node's request: any commit touching paths outside `auto_apply_paths` (or deleting/overwriting existing user files) is automatically downgraded to `require-review` and staged under `proposal/<ws>/<id>`.
> - **Merging into the user's live workspace:** When `live` advances while the user's device holds `ws/user/`, `kleya-spaced` performs a 3-way merge of `live` with any uncommitted local edits in `ws/user/` in memory via `jj-lib`, applies non-conflicting file updates atomically into `redb`, and notifies attached local mounts and client watchers.
>
> ---
>
> ## First-class conflict surfacing
>
> When a 3-way merge between `live` (or an applied proposal) and concurrent local edits produces conflicting hunks in a file:
>
> 1. `jj-lib` records the structured conflict in the merged commit's `NativeCommitObject.root_tree` without blocking further saves or moving the workspace to `ws/.quarantine/`.
> 2. On disk (and through local filesystem adapters), `ws/user/` keeps the **user's readable file content** untouched — raw Git/jj conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`) are never written into a non-technical user's document.
> 3. `kleya-spaced` exposes one `NativeConflict` entry per conflicted path carrying `conflict_id`, `path`, `is_binary`, `base_blake3`, `local_blake3`, `remote_blake3`, `remote_author`, `remote_summary`, and `detected_at_ms`.
> 4. Resolving via `ResolveConflict` (`keep-mine`, `take-theirs`, or `write-resolved` with caller-supplied merged content) writes a new `jj` commit clearing the conflict in `NativeCommitObject.root_tree`, updates the workspace file atomically, and publishes the updated `live` operation head.
>
> ---
>
> ## History and rollback semantics
>
> - **History feed (`ListHistory`):** Walks `OpStore` backwards from the active `OpHeadRecord`s (paginated, `NATIVE_HISTORY_PAGE_MAX = 64` entries per call), returning human-oriented `HistoryEntry` records: `op_id`, `timestamp_ms`, `actor` (`AuthorIdentity` + optional `workspace` + verification status), `summary`, `changed_paths` (capped at `NATIVE_HISTORY_PATHS_SHOWN = 32` with total count), `kind` (`edit`, `checkpoint`, `agent-applied`, `proposal-applied`, `rollback`, `conflict-resolved`), and `checkpoint_name` if pinned.
> - **Whole-Space rollback (`Rollback` with empty `paths`):**
>   - If `target_op_id` is the latest operation or the caller requests `mode = "restore-state"`, `space-jj` performs an atomic `op restore` creating a **new** forward operation whose `View` matches `target_op_id` (so rollback itself is undoable and never rewrites published history).
>   - If the caller requests `mode = "undo-operation"` on an earlier agent operation while newer user edits exist on top, `space-jj` runs a 3-way `backout` (inverse merge) of that operation's commits onto `live`, preserving subsequent user edits and surfacing any conflicting paths as `NativeConflict` entries.
> - **Single-file or folder rollback (`Rollback` with non-empty `paths`):** Restores only the named relative paths from `target_op_id` (or `checkpoint/<name>`) into a new forward commit on `live`, leaving all other files untouched.
>
> ---
>
> ## Semantic IPC and CLI dispatch
>
> Every operation below runs over `caps/spaces/<space>.sock` (`SpaceIpcRequest` / `SpaceIpcResponse`, `ipc_version = 1`) and rejects non-Native Spaces (`VcsMode != Native`) with `invalid` (CLI exit `2`):
>
> | IPC `kind` | CLI subcommand | Grant required |
> |---|---|---|
> | `checkpoint-create` | `kleya space checkpoint create <space> <label> [--ws <ws>] [--note <text>] [--json]` | Writer (`--shared-write` for `live`; workspace writer when targeting `--ws`) |
> | `checkpoint-list` | `kleya space checkpoint list <space> [--json]` | Any live grant |
> | `checkpoint-delete` | `kleya space checkpoint delete <space> <label> [--yes]` | Unlimited writer (`--shared-write`) |
> | `history-list` | `kleya space history <space> [--limit <n>] [--after <op_id>] [--path <rel>] [--json]` | Any live grant |
> | `rollback` | `kleya space rollback <space> (--to <op_id> \| --checkpoint <label> \| --undo <op_id>) [--path <rel>...] [--dry-run] [--yes] [--json]` | Unlimited writer (`--shared-write`) |
> | `proposal-submit` | `kleya space proposal submit <space> --ws <ws> --title <text> [--auto-apply]` | Writer for `<ws>` |
> | `proposal-list` | `kleya space proposal list <space> [--json]` | Any live grant |
> | `proposal-apply` | `kleya space proposal apply <space> <proposal_id> [--json]` | Unlimited writer (`--shared-write`) |
> | `proposal-discard` | `kleya space proposal discard <space> <proposal_id> [--yes]` | Unlimited writer (or owning workspace writer) |
> | `conflict-list` | `kleya space conflict list <space> [--json]` | Any live grant |
> | `conflict-resolve` | `kleya space conflict resolve <space> <conflict_id> (--keep-mine \| --take-theirs \| --file <path>) [--json]` | Unlimited writer (`--shared-write`) |
>
> Destructive CLI commands (`checkpoint delete`, `rollback` without `--dry-run`, `proposal discard`) follow Kleya's terminal confirmation rule: prompt on stderr naming the exact target, default negative, and exit `10` (`UserAborted`) when declined or non-interactive without `--yes`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Most knowledge/productivity files are UTF-8 text (Markdown, YAML, JSON, plain text) suitable for 3-way line-level merging; binary files (PDFs, images, Office archives) always produce a whole-file `NativeConflict` when modified concurrently on two sides.
>
> **Decisions**
>
> - *Forward-only rollback.* **Model every rollback as a new `jj` operation rather than deleting operations.** Guarantees an accidental rollback can itself be undone and preserves monotonic S3 `OpHeadRecord` ancestry.
> - *Never write raw conflict markers into user files.* **Keep the user's version readable on disk and expose structured `NativeConflict` records.** Raw `<<<<<<<` markers break Markdown parsers, YAML frontmatter, and non-technical workflows.
> - *Append-only rule for workspace-scoped Nodes.* **Reject rebase and history-rewrite operations from limited grants.** Structurally prevents the opposite-rebase operation-merge failure mode and keeps autonomous Node runs cleanly reversible via `backout`.
> - *Server/Integrator-side `auto_apply_paths` enforcement.* **Never trust an autonomous Node's self-declared `--auto-apply` flag outside the owner's configured path allowlist.** A compromised or hallucinating email-triage agent cannot silently overwrite user documents outside `inbox/**`.
>
> **Open questions**
>
> - *Path allowlist storage.* Should `auto_apply_paths` live in root-signed `SpaceManifest` (immutable unless re-signed) or in a root-signed mutable `SpacePolicy` record in S3 alongside `access.signed` so the user can adjust agent auto-apply rules without recreating the Space?

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `CheckpointName` | `^[a-z0-9][a-z0-9._-]{0,62}$` (max 63 bytes) | User-facing checkpoint label mapped to `checkpoint/<name>` |
> | `ProposalId` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes) | Identifier of an autonomous agent proposal under `proposal/<ws>/<id>` |
> | `IntegrationMode` | `auto-apply` \| `require-review` | Requested integration policy for an autonomous Node commit |
> | `RollbackMode` | `restore-state` \| `undo-operation` | Whole-state restore vs. 3-way inverse backout mode for `rollback` |
> | `ConflictResolution` | `keep-mine` \| `take-theirs` \| `write-resolved` | Resolution strategy for `conflict-resolve` |
> | `NATIVE_CHECKPOINT_DEBOUNCE_SECONDS` | `30` | Quiet period before auto-checkpointing a dirty Native Space workspace |
> | `NATIVE_CHECKPOINT_MAX_DELAY_SECONDS` | `300` | Maximum age of an uncommitted edit before forcing an auto-checkpoint |
> | `NATIVE_COALESCE_WINDOW_SECONDS` | `600` | Window within which unpublished consecutive auto-checkpoints may coalesce |
> | `NATIVE_SUMMARY_CHARS_MAX` | `256` | Maximum length of an auto-generated or user-supplied checkpoint/proposal summary |
> | `NATIVE_HISTORY_PAGE_MAX` | `64` | Maximum `HistoryEntry` items returned in one `history-list` response |
> | `NATIVE_HISTORY_PATHS_SHOWN` | `32` | Maximum changed paths listed per `HistoryEntry` |
> | `NATIVE_CONFLICTS_PAGE_MAX` | `64` | Maximum `NativeConflict` entries returned in one `conflict-list` response |
> | `NATIVE_PROPOSALS_MAX` | `256` | Maximum pending proposals tracked across one Native Space |

Compile-time assertions in `space-core::limits` verify `NATIVE_CHECKPOINT_DEBOUNCE_SECONDS < NATIVE_CHECKPOINT_MAX_DELAY_SECONDS` and `NATIVE_CHECKPOINT_MAX_DELAY_SECONDS <= NATIVE_COALESCE_WINDOW_SECONDS`.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`CheckpointInfo`** — summary of a `checkpoint/<name>` bookmark (`name`, `op_id`, `commit_id`, `created_at_ms`, `author`, `note`).
> - **`ProposalInfo`** — autonomous agent contribution tracked under `proposal/<workspace>/<id>` (`id`, `workspace`, `title`, `op_id`, `commit_id`, `base_commit_id`, `author`, `created_at_ms`, `changed_files`, `status`: `pending` | `applied` | `discarded`).
> - **`NativeConflict`** — structured 3-way merge conflict on a Native Space path (`conflict_id`, `path`, `is_binary`, `base_blake3`, `local_blake3`, `remote_blake3`, `remote_author`, `remote_summary`, `detected_at_ms`).
> - **`HistoryEntry`** — human-oriented operation log item returned by `history-list` (`op_id`, `commit_id`, `timestamp_ms`, `kind`, `author`, `workspace`, `verified`, `summary`, `changed_paths`, `total_changed_paths`, `checkpoint_name`).

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space verify-commit <name> <rev> [--json]
> kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
> ```

Becomes:

> ```text
> kleya space checkpoint <create <name> <label> [--ws <ws>] [--note <text>] [--json] | list <name> [--json] | delete <name> <label> [--yes]>
> kleya space history <name> [--limit <n>] [--after <op_id>] [--path <rel>] [--json]
> kleya space rollback <name> (--to <op_id> | --checkpoint <label> | --undo <op_id>) [--path <rel>...] [--dry-run] [--yes] [--json]
> kleya space proposal <submit <name> --ws <ws> --title <text> [--auto-apply] | list <name> [--json] | apply <name> <id> [--json] | discard <name> <id> [--yes]>
> kleya space conflict <list <name> [--json] | resolve <name> <id> (--keep-mine | --take-theirs | --file <path>) [--json]>
> kleya space verify-commit <name> <rev> [--json]
> kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **`checkpoint`, `history`, `rollback`, `proposal`, and `conflict`** operate on [Native Spaces](11-native-workflows-and-ipc.md) over `caps/spaces/<name>.sock` and exit `2` (`ConfigInvalid`) on Code Spaces (`git`, `jj`, `both`). All `--json` variants emit versioned `CliEnvelope` (`JsonList` for `list` and `history`; `JsonData` for `create`, `rollback`, `apply`, and `resolve`).

### `.specs/spaces/README.md` → table (Add)

> | [`specs/11-native-workflows-and-ipc.md`](specs/11-native-workflows-and-ipc.md) | Native Space checkpoints, history, rollback, autonomous proposals, conflict surfacing, and semantic IPC |

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

Becomes:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|checkpoint|history|rollback|proposal|conflict|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

> - `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

Becomes:

> - `kleya space <init|mount|unmount|status|store|ws|attach|checkpoint|history|rollback|proposal|conflict|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

### `.specs/02-cli-surface.md` → Output conventions (Add)

> In Native Spaces, `kleya space checkpoint list --json`, `kleya space history --json`, `kleya space proposal list --json`, and `kleya space conflict list --json` emit `CliEnvelope` list items, while `kleya space checkpoint create --json`, `kleya space rollback --json`, `kleya space proposal apply --json`, and `kleya space conflict resolve --json` emit `CliEnvelope` single-record `data` payloads. `kleya space checkpoint delete`, `kleya space rollback` (without `--dry-run`), and `kleya space proposal discard` prompt for confirmation on stderr (default negative, skipped by `--yes`).

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

Becomes:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|checkpoint\|history\|rollback\|proposal\|conflict\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify Native Space workflows over loopback daemons: quiet-debounce auto-checkpointing (at `limit - 1`, `limit`, and `limit + 1`), forward-only whole-Space `restore-state` and `undo-operation` (`backout`) rollback, single-path restore, named checkpoint creation/deletion and GC retention, append-only enforcement rejecting rebase attempts from workspace-scoped grants, `auto_apply_paths` downgrading out-of-scope agent edits to `proposal/*`, and concurrent Markdown edits producing clean auto-merges or structured `NativeConflict` entries without writing raw conflict markers into workspace files.

---

## Type changes

```json
{
  "$comment": "Folds into .specs/spaces/specs/canonical-types.schema.json on merge. New: CheckpointName, ProposalId, IntegrationMode, RollbackMode, ConflictResolution, CheckpointInfo, ProposalInfo, NativeConflict, HistoryEntry. Extended: SpaceIpcRequest and SpaceIpcResponse gain native workflow variants.",
  "$defs": {
    "CheckpointName": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9._-]{0,62}$",
      "maxLength": 63
    },
    "ProposalId": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
      "maxLength": 63
    },
    "IntegrationMode": {
      "type": "string",
      "enum": ["auto-apply", "require-review"]
    },
    "RollbackMode": {
      "type": "string",
      "enum": ["restore-state", "undo-operation"]
    },
    "ConflictResolution": {
      "type": "string",
      "enum": ["keep-mine", "take-theirs", "write-resolved"]
    },
    "CheckpointInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "op_id", "commit_id", "created_at_ms", "author"],
      "properties": {
        "name": { "$ref": "#/$defs/CheckpointName" },
        "op_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "commit_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "created_at_ms": { "type": "integer", "minimum": 0 },
        "author": { "$ref": "#/$defs/AuthorIdentity" },
        "note": { "type": ["string", "null"], "maxLength": 256 }
      }
    },
    "ProposalInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "workspace", "title", "op_id", "commit_id", "base_commit_id", "author", "created_at_ms", "changed_files", "status"],
      "properties": {
        "id": { "$ref": "#/$defs/ProposalId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "title": { "type": "string", "minLength": 1, "maxLength": 256 },
        "op_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "commit_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "base_commit_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "author": { "$ref": "#/$defs/AuthorIdentity" },
        "created_at_ms": { "type": "integer", "minimum": 0 },
        "changed_files": { "type": "integer", "minimum": 0 },
        "status": { "enum": ["pending", "applied", "discarded"] }
      }
    },
    "NativeConflict": {
      "type": "object",
      "additionalProperties": false,
      "required": ["conflict_id", "path", "is_binary", "local_blake3", "remote_blake3", "remote_author", "remote_summary", "detected_at_ms"],
      "properties": {
        "conflict_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "path": { "type": "string", "minLength": 1, "maxLength": 4096 },
        "is_binary": { "type": "boolean" },
        "base_blake3": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "local_blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "remote_blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "remote_author": { "$ref": "#/$defs/AuthorIdentity" },
        "remote_summary": { "type": "string", "maxLength": 256 },
        "detected_at_ms": { "type": "integer", "minimum": 0 }
      }
    },
    "HistoryEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["op_id", "commit_id", "timestamp_ms", "kind", "author", "verified", "summary", "changed_paths", "total_changed_paths"],
      "properties": {
        "op_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "commit_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "timestamp_ms": { "type": "integer", "minimum": 0 },
        "kind": { "enum": ["edit", "checkpoint", "agent-applied", "proposal-applied", "rollback", "conflict-resolved"] },
        "author": { "$ref": "#/$defs/AuthorIdentity" },
        "workspace": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }]
        },
        "verified": { "type": "boolean" },
        "summary": { "type": "string", "maxLength": 256 },
        "changed_paths": {
          "type": "array",
          "maxItems": 32,
          "items": { "type": "string", "minLength": 1, "maxLength": 4096 }
        },
        "total_changed_paths": { "type": "integer", "minimum": 0 },
        "checkpoint_name": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/CheckpointName" }]
        }
      }
    },
    "NativeWorkflowIpcRequestVariants": {
      "$comment": "Variants appended to SpaceIpcRequest.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "name"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "checkpoint-create" },
            "name": { "$ref": "#/$defs/CheckpointName" },
            "workspace": {
              "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }]
            },
            "note": { "type": ["string", "null"], "maxLength": 256 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "checkpoint-list" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "name"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "checkpoint-delete" },
            "name": { "$ref": "#/$defs/CheckpointName" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "history-list" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 64, "default": 32 },
            "after": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            },
            "path": { "type": ["string", "null"], "minLength": 1, "maxLength": 4096 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "mode"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "rollback" },
            "mode": { "$ref": "#/$defs/RollbackMode" },
            "target_op_id": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            },
            "checkpoint": {
              "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/CheckpointName" }]
            },
            "paths": {
              "type": "array",
              "default": [],
              "items": { "type": "string", "minLength": 1, "maxLength": 4096 }
            },
            "dry_run": { "type": "boolean", "default": false }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "workspace", "title", "auto_apply"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "proposal-submit" },
            "workspace": { "$ref": "#/$defs/WorkspaceName" },
            "title": { "type": "string", "minLength": 1, "maxLength": 256 },
            "auto_apply": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "proposal-list" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "id"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "proposal-apply" },
            "id": { "$ref": "#/$defs/ProposalId" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "id"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "proposal-discard" },
            "id": { "$ref": "#/$defs/ProposalId" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "conflict-list" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "conflict_id", "resolution"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "conflict-resolve" },
            "conflict_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "resolution": { "$ref": "#/$defs/ConflictResolution" },
            "resolved_path": { "type": ["string", "null"], "minLength": 1, "maxLength": 4096 }
          }
        }
      ]
    },
    "NativeWorkflowIpcResponseVariants": {
      "$comment": "Variants appended to SpaceIpcResponse.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "checkpoint"],
          "properties": {
            "kind": { "const": "checkpoint" },
            "checkpoint": { "$ref": "#/$defs/CheckpointInfo" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "checkpoints"],
          "properties": {
            "kind": { "const": "checkpoints" },
            "checkpoints": { "type": "array", "items": { "$ref": "#/$defs/CheckpointInfo" } }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "entries", "has_more"],
          "properties": {
            "kind": { "const": "history" },
            "entries": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/HistoryEntry" } },
            "has_more": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "op_id", "restored_paths", "conflicts"],
          "properties": {
            "kind": { "const": "rolled-back" },
            "op_id": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ],
              "description": "Created forward OperationId, or null when dry_run is true."
            },
            "restored_paths": { "type": "array", "items": { "type": "string" } },
            "conflicts": { "type": "array", "items": { "$ref": "#/$defs/NativeConflict" } }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "proposal"],
          "properties": {
            "kind": { "const": "proposal" },
            "proposal": { "$ref": "#/$defs/ProposalInfo" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "proposals"],
          "properties": {
            "kind": { "const": "proposals" },
            "proposals": { "type": "array", "maxItems": 256, "items": { "$ref": "#/$defs/ProposalInfo" } }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "conflicts"],
          "properties": {
            "kind": { "const": "conflicts" },
            "conflicts": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/NativeConflict" } }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "conflict_id", "op_id", "path"],
          "properties": {
            "kind": { "const": "conflict-resolved" },
            "conflict_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "op_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "path": { "type": "string", "minLength": 1, "maxLength": 4096 }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

1. Add `CheckpointName`, `ProposalId`, `CheckpointInfo`, `ProposalInfo`, `NativeConflict`, `HistoryEntry`, and the IPC variants in `crates/space-core/src/model/ipc.rs` and `crates/space-core/src/model/identifiers.rs`.
2. Implement bookmark namespace validation, 3-way Markdown/text merge with conflict extraction, `restore-state`, and `backout` in `crates/space-jj/src/workflows.rs`.
3. Add the auto-checkpoint debounce loop and Integrator background pass in `crates/space-daemon/src/service/native.rs`, reusing `flushes.wanted` edit signals from `crates/space-nfs/src/vfs.rs`.
4. Wire the five CLI subcommands (`checkpoint`, `history`, `rollback`, `proposal`, `conflict`) in `crates/kleya-cli/src/clap_args.rs` and `crates/kleya-cli/src/space/native.rs`, keeping all output through `crates/kleya-cli/src/output.rs`.

---

## Merge plan

1. Merge [`2026-12-27-native_space_storage.md`](2026-12-27-native_space_storage.md) first.
2. Create `.specs/spaces/specs/11-native-workflows-and-ipc.md` from the new-page block above and add it to `.specs/spaces/README.md` and `AGENTS.md`.
3. Apply each `Modify` and `Add` block under `Proposed changes` to its canonical page and update each page's `**Date:**`.
4. Fold `Type changes` into `.specs/spaces/specs/canonical-types.schema.json` (appending the `NativeWorkflowIpc*Variants` entries to `SpaceIpcRequest.oneOf` and `SpaceIpcResponse.oneOf`).
5. Update this file's status to `Merged` with `**Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, add one `../` to each relative link, and move its index entry in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- Auto-checkpointing runs only while a workspace lease is held and unfenced; edits made while suspended wait in `redb` and checkpoint upon resume.

**Decisions**

- *Three fixed bookmark prefixes.* **Reserve `live`, `checkpoint/*`, and `proposal/*/*` instead of exposing arbitrary `jj` bookmark names.** Keeps user milestones, autonomous agent proposals, and canonical state unambiguous for UI clients and GC retention.
- *Read-only conflict surfacing on disk.* **Keep the user's file intact and expose `NativeConflict` over IPC.** Prevents automated background merges from corrupting open documents in Finder or Markdown editors.

**Open questions**

- *Mutable policy record for `auto_apply_paths`.* Should `auto_apply_paths` live in a new root-signed S3 record (`policy.sealed`) so owners can update autonomous agent auto-apply rules after `init`, or inside `SpaceConfig` on the Integrator host?
