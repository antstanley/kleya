# Change: Cross-platform local filesystem access for Native Spaces (Client Facade, File Provider, CfApi, Android SAF, and Linux)

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** spaces, architecture, testing

Native Spaces will expose local document access to non-technical users across macOS, Windows, Linux, iOS, and Android through one shared Rust client facade (`crates/space-client`) and thin OS-native adapters — macOS/iOS `NSFileProviderReplicatedExtension`, Windows Cloud Filter (`CfApi`), Android `DocumentsProvider` (SAF), and Linux unprivileged local-folder sync or projected loopback NFSv3 — all backed by the same `kleya-spaced` engine and S3 bucket format.

---

## Motivation

Even with an embedded `jj-lib` engine (`2026-12-27-native_space_storage.md`) and semantic checkpoint/rollback/proposal IPC (`2026-12-27-native_space_workflows.md`), a non-technical user still needs their Native Space to appear as an ordinary local folder in Finder, Windows Explorer, Linux file managers, iOS Files.app, or Android Files — with zero `repo/`, `ws/`, `shared/`, `.jj/`, or `.quarantine/` internals visible, and with native cloud placeholders, Spotlight/Explorer integration, and a lightweight companion UI for undo, checkpoints, and agent proposals.

Because `kleya-spaced` already supports `headless: true` on `AttachGrant`, desktop platforms can run `kleya-spaced --headless` behind a thin OS-native file provider communicating over a local `0600` socket or named pipe (with out-of-band file staging so large blobs never traverse JSON IPC), while iOS and Android can embed the exact same pure-Rust `space-core` + `space-s3` + `space-jj` engine in-process via UniFFI in S3-direct mode.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/13-local-clients-and-file-providers.md` | Shared `space-client` facade, stable `ItemId` / `ItemVersion` / `SyncAnchor` contract, out-of-band staging data plane, projected NFSv3 mode, and per-OS adapter contracts (macOS, Windows, Linux, iOS, Android) |
| [`spaces/specs/00-overview.md`](../spaces/specs/00-overview.md) | Scope Code Space NFSv3 non-goal and document Native Space OS File Provider / CfApi / mobile embedded clients |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `ItemId`, `ItemVersion`, `ItemMeta`, `SyncAnchor`, `MountProjection`, `ClientEvent`, and client-facade limits |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Add desktop OS metadata default `LocalScratch` patterns for Native Spaces |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | Add projected workspace root export (`projection = "workspace"`) and optional macOS `browseable` mount parameter |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `--socket-dir` and `--staging-dir` on `kleya-spaced serve` for sandboxed App Group / named-pipe integration, plus item/staging IPC requests |
| [`spaces/README.md`](../spaces/README.md) | Index `specs/13-local-clients-and-file-providers.md` |
| [`architecture-principles.md`](../architecture-principles.md) | Add `crates/space-client` and document mobile UniFFI embedding and optional Windows daemon/CfApi boundary (keeping `kleya-cli`, `kleyad`, and `kleya-core` untouched) |
| [`08-testing.md`](../08-testing.md) | Add regression coverage for `space-client` contract, rename-preserving `ItemId`, `SyncAnchor` diffs, staging transfers, and projected NFSv3 mounts |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

Depends on [`2026-12-27-native_space_storage.md`](2026-12-27-native_space_storage.md) and [`2026-12-27-native_space_workflows.md`](2026-12-27-native_space_workflows.md) (Linux `local-copy` mode also builds on [`2026-12-26-space_without_mount.md`](2026-12-26-space_without_mount.md)). User documentation in the same delivery: `docs/spaces.md` and `docs/architecture.md`.

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/spaces/specs/13-local-clients-and-file-providers.md` → new page (Add)

> # 13 — Local Filesystem Access and Cross-Platform Clients for Native Spaces
>
> **Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`10-native-spaces.md`](10-native-spaces.md), [`11-native-workflows-and-ipc.md`](11-native-workflows-and-ipc.md), and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).
>
> Native Spaces expose a user's workspace as a clean local document tree across macOS, Windows, Linux, iOS, and Android without exposing `repo/`, `ws/`, `shared/`, `artifacts/`, or `.jj/`. One Rust client facade (`crates/space-client`) implements the item, sync-anchor, content-hydration, and semantic-VCS contract across two runtime modes: **daemon IPC mode** on desktops (talking to headless `kleya-spaced` + `kleyad`) and **embedded S3-direct mode** on mobile (compiled via UniFFI with zero persistent background daemon).
>
> ---
>
> ## Responsibilities
>
> 1. Provide stable `ItemId`, `ItemVersion`, and `SyncAnchor` (`OperationId`) abstractions over `redb` and `space-jj` for native OS cloud-drive extensions.
> 2. Transfer file contents out-of-band (staging files / `clonefile` / file descriptors) so large documents never pass through JSON IPC frames.
> 3. Perform optimistic concurrency checks on `modify_item` and run automatic `jj-lib` 3-way merges on concurrent edits without corrupting files on disk.
> 4. Support projected workspace-root loopback NFSv3 mounts (`space-nfs`) and unprivileged local-folder sync (`local-copy`) on Linux desktops.
> 5. Enforce bounded memory and cache limits on constrained mobile extensions (`MOBILE_CACHE_MAX_MIB`, `MOBILE_REDB_PAGES_BYTES`).
>
> ---
>
> ## Runtime topology across platforms
>
> ```text
>  Desktops (macOS, Windows, Linux)                Mobile (iOS, Android)
>  ────────────────────────────────                ─────────────────────
>  Thin OS Adapter                                 Native Mobile App + Extension
>  • macOS:  Kleya.app + FileProvider .appex       • iOS:     NSFileProvider .appex
>  • Win:    CfApi sync-root provider (Rust)       • Android: DocumentsProvider (SAF)
>  • Linux:  local-copy OR projected NFSv3                    │ UniFFI (in-process)
>            │ 0600 AF_UNIX / Named Pipe                      ▼
>            │ + out-of-band staging dir            crates/space-client (embedded)
>            ▼                                      space-core + space-s3 + space-jj
>  kleya-spaced --headless (+ kleyad P2P)           (S3-direct, bounded RAM cache)
> ```
>
> | Platform | Engine packaging | OS filesystem adapter | Local keystore |
> |---|---|---|---|
> | **macOS** | `kleya-spaced --headless` + `kleyad` (Login Item, socket in App Group container) | `KleyaFileProvider.appex` (`NSFileProviderReplicatedExtension`) in `Kleya.app` | macOS Keychain |
> | **Windows** | `kleya-spaced --headless` + `kleyad` (user service, owner-only named pipe) | Rust `CfApi` sync-root provider (`windows-rs`) | Windows Credential Manager |
> | **Linux (Desktop)** | `kleya-spaced` + `kleyad` (`systemd --user` or system unit) | Unprivileged `local-copy` folder sync (default) or projected loopback `NFSv3` (`space-nfs`) | Secret Service (`libsecret`) or `0600` key file |
> | **Linux (Nodes)** | `kleya-spaced` + `kleyad` | Loopback `NFSv3` (VM/bare metal) or `local-copy` (Fargate/Lambda) | Ephemeral `SpaceGrant` in RAM |
> | **iOS / iPadOS** | Embedded XCFramework (`space-client` via UniFFI, S3-direct, no `kleyad`) | `NSFileProviderReplicatedExtension` (Files.app) | iOS Keychain (Secure Enclave) |
> | **Android** | Embedded `.so` (`space-client` via UniFFI, S3-direct + `WorkManager`, no `kleyad`) | `DocumentsProvider` (Storage Access Framework) + optional folder-sync bridge | Android Keystore |
>
> ---
>
> ## Shared client facade contract (`crates/space-client`)
>
> Every OS adapter speaks the same item and workflow contract, whether invoked over `kleya-spaced` IPC (desktop) or directly in-process via UniFFI (mobile):
>
> ### Stable identifiers, versions, and sync anchors
>
> - **`ItemId`:** Immutable 16-byte identifier (`32` lowercase hex chars) assigned per file or directory in `redb` (`ROOT_ITEM_ID` is fixed for the workspace root). Local renames and moves keep the same `ItemId`. When `space-jj` integrates a remote operation from another host or autonomous Node, any `(removed_path, Blake3Digest)` paired with `(added_path, Blake3Digest)` in the same commit transfers the existing `ItemId` so Finder, Explorer, and open editors track the move without breaking open documents.
> - **`ItemVersion`:** Pair of `content_version` (`Blake3Digest` of the file's plaintext payload or `FileId`, all zeros for directories) and `metadata_version` (`BLAKE3` over `(parent_id, name, mtime_ms, mode, conflict_id)`).
> - **`SyncAnchor`:** The `jj` `OperationId` (`Blake3Digest`) representing the workspace state last enumerated by the OS adapter. `enumerate_changes(since)` computes `jj-lib` `Tree::diff_stream` between `since` and the current `live` operation (bounded by `CLIENT_CHANGE_PAGE_MAX = 512` items per call), returning `updated: Vec<ItemMeta>`, `deleted: Vec<ItemId>`, `next_anchor: SyncAnchor`, and `has_more: bool`. If `since` is older than the pruned `op_log_retention_days` window, the facade returns `SyncAnchorExpired` (IPC response `kind = "sync-anchor-expired"`) so the OS adapter triggers a full re-enumeration.
>
> ### Core operations
>
> | Operation | Behavior |
> |---|---|
> | `get_item(item_id)` | Returns `ItemMeta` from local `redb` (0 ms WAN). |
> | `enumerate_dir(parent_id, cursor)` | Paginated directory listing (`CLIENT_DIR_PAGE_MAX = 512` entries) excluding desktop OS junk and internal files. |
> | `enumerate_changes(since_anchor)` | Exact `jj` tree delta since `since_anchor` for working-set incremental sync (or `sync-anchor-expired` if pruned). |
> | `stage_read(item_id, expected_content_version)` | Hydrates file chunks via `ChunkHydrator` (local LRU → P2P → S3 `Range GET`) into a fresh `0600` staging file (`staged_name`, resolved inside `--staging-dir` by `space-client`, or streamed directly via UniFFI callback on mobile), reporting byte progress. Returns `(staged_name, content_version, size)`. |
> | `commit_write(op, base_version, staged_name)` | Handles create, modify, move, and delete. On desktop, the adapter places incoming bytes in `--staging-dir` (via APFS `clonefile` on macOS when on the same volume) and passes opaque `staged_name`; `kleya-spaced` FastCDC-chunks into encrypted `upper/` extents and unlinks the staging file immediately. If `base_version` is behind `live`, runs `jj-lib` 3-way merge: clean merges return the merged `ItemMeta` + `merged_staged_name`; conflicting hunks preserve the user's bytes and record a [`NativeConflict`](11-native-workflows-and-ipc.md#first-class-conflict-surfacing). |
> | `watch_changes()` | Server-push notification stream (`ClientEvent::WorkingSetChanged { anchor }`, `ConflictAdded`, `ProposalAdded`, `SyncStateChanged`) waking the OS adapter (`NSFileProviderManager.signalEnumerator`, Windows `CfUpdatePlaceholder`, Android `ContentResolver.notifyChange`) within `CLIENT_NOTIFY_DEBOUNCE_MS` (500 ms). |
> | Semantic VCS calls | Passes through `checkpoint_create`, `checkpoint_list`, `checkpoint_delete`, `history_list`, `rollback`, `proposal_list`, `proposal_apply`, `proposal_discard`, `conflict_list`, and `conflict_resolve` from [`11-native-workflows-and-ipc.md`](11-native-workflows-and-ipc.md). |
>
> ---
>
> ## Desktop staging and sandbox discipline
>
> - **Out-of-band file transfer:** File bodies never enter JSON IPC frames (`IPC_FRAME_BYTES_MAX = 65_536`). `stage-read` and `commit-write` exchange only opaque staging filenames within the configured `--staging-dir` (`0700`, owner-only, validated with no `/` or `..` components).
> - **Staging hygiene:** `kleya-spaced` removes every consumed staging file immediately after ingest and sweeps orphaned staging files older than `STAGING_ORPHAN_TTL_SECONDS` (300 s) on startup and on a periodic pass.
> - **macOS App Group layout:** `Kleya.app` configures `kleya-spaced serve --space <name> --socket-dir <group>/run --staging-dir <group>/staging` inside `~/Library/Group Containers/<TEAM>.dev.kleya/` so the sandboxed `KleyaFileProvider.appex` connects without relaxing macOS App Sandbox rules.
> - **Windows named pipe:** `kleya-spaced` listens on `\\.\pipe\kleya-space-<sid>-<name>` with an owner-only DACL matching the current user SID.
>
> ---
>
> ## Projected loopback NFSv3 mode (Linux and macOS fallback)
>
> For hosts that mount a Native Space via loopback NFSv3 rather than a File Provider extension, `AttachGrant` accepts `projection = "workspace"` (valid only when `workspace` is set and `vcs == "native"`):
>
> - `MOUNTv3` returns the file handle of `ws/<workspace>/` as the mount root rather than `ROOT_INO`.
> - `LOOKUP("..")` at the workspace root clamps to the workspace root handle, preventing traversal to `ws/`, `shared/`, or `artifacts/`.
> - Desktop OS metadata patterns (`**/.DS_Store`, `**/._*`, `**/.Spotlight-V100/`, `**/.Trashes/`, `**/.fseventsd/`, `**/~$*`, `**/.obsidian/workspace.json`) are added to default Slice 4 (`LocalScratch`) rules on Native Spaces so OS noise stays host-local and never triggers auto-checkpoints.
> - On macOS projected mounts, `mount_nfs` omits `nobrowse` when `browseable = true` is requested so the Space appears in Finder.
>
> ---
>
> ## Mobile constraints (iOS and Android)
>
> - **No `kleyad` / `iroh` daemon on mobile:** Mobile adapters instantiate `space-client` in `S3Direct` mode (using `space-s3` directly, with `k_local` derived from the `KeyEnvelope` unlocked via iOS Keychain / Android Keystore).
> - **Bounded memory:** `space-client` enforces `MOBILE_CACHE_MAX_MIB` (default `256` MiB), `MOBILE_REDB_PAGES_BYTES` (`1_048_576` bytes), and `MOBILE_HYDRATION_INFLIGHT_MAX` (`4` chunks) so iOS `NSFileProviderReplicatedExtension` stays safely within iOS's strict `.appex` memory ceiling.
> - **Background sync:** iOS wakes the `.appex` on Files.app access and silent push / `BGAppRefreshTask`; Android serves `DocumentsProvider` on demand and schedules periodic `WorkManager` passes to flush pending local commits and pull new `OpHeadRecord`s.
>
> ---
>
> ## Companion desktop and mobile UI scope
>
> Because POSIX filesystems and OS File Providers do not expose VCS verbs, the companion app (`Kleya.app` menu-bar UI on macOS, tray app on Windows/Linux, main app screen on iOS/Android) provides four views over `space-client`:
>
> 1. **Activity & Undo:** Displays `HistoryEntry` feed with one-click **Undo** (`rollback --undo`) and **Restore** (`rollback --to`).
> 2. **Checkpoints:** Lists `checkpoint/*` milestones with **Save Checkpoint** and per-file or full-Space **Restore**.
> 3. **Agent Proposals:** Lists `proposal/*` entries with file diffs and **Apply** / **Discard** actions.
> 4. **Conflicts:** Lists active `NativeConflict` cards with side-by-side preview and **Keep Mine** / **Use Agent Version** / **Save Merged** actions.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - macOS 13+, Windows 10 1903+ (`CfApi`), iOS 16+, and Android 11+ (SAF `DocumentsProvider`) are the supported native OS adapter floors.
> - APFS `clonefile` is available on macOS volumes hosting both the File Provider container and the App Group staging directory; cross-volume moves fall back to buffered copy.
>
> **Decisions**
>
> - *Headless `kleya-spaced` + thin OS adapters instead of a separate sync engine.* **Keep all crypto, `jj-lib`, packlets, and S3 logic in Rust (`crates/space-client` / `kleya-spaced`).** Eliminates duplicating distributed storage logic in Swift, Kotlin, and C#/Win32.
> - *Out-of-band staging directory for desktop file transfers.* **Never base64-encode file payloads into JSON IPC.** Keeps `IPC_FRAME_BYTES_MAX` at 64 KiB and allows streaming gigabyte files with bounded RAM.
> - *S3-direct embedded mode on mobile.* **Omit `kleyad` / `iroh` on iOS and Android.** Mobile OSes aggressively suspend background network daemons; S3-direct `Range GET` works reliably across cellular handoffs and app extensions.
> - *Use `OperationId` as `NSFileProviderSyncAnchor`.* **Leverage `jj-lib` tree diffs for incremental OS enumerations.** Avoids full-tree polling and gives exact rename/delete/update deltas after every autonomous Node run.
>
> **Open questions**
>
> - *Design guidelines page for visual apps.* Before implementing `Kleya.app` or the mobile UI screens, create a visual design guidelines spec via the `design-guidelines` skill covering phone, tablet, and desktop layouts (currently `.specs/design-guidelines.md` covers terminal UX only).
> - *Android raw-path app compatibility (e.g. Obsidian).* Should the Android app include an opt-in SAF-tree folder-sync worker in the initial release, or rely exclusively on `DocumentsProvider` + an in-app Markdown viewer first?
> - *Windows IPC transport in workspace.* Adding Windows named-pipe support to `kleya-spaced` expands `space-daemon` beyond the current Unix-only target matrix (`{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin`); confirm adding `x86_64-pc-windows-msvc` / `aarch64-pc-windows-msvc` to CI and `cargo-dist` before starting the Windows adapter PR.

### `.specs/spaces/specs/00-overview.md` → Non-goals (Modify)

Current text:

> - Native Windows mounts (Linux under WSL remains compatible with the Windows Credential Manager bridge for operator key and grant lookup via `kleya`).

Becomes:

> - Native Windows NFSv3 mounts for Code Spaces (Linux under WSL remains compatible with the Windows Credential Manager bridge for operator key and grant lookup via `kleya`; Native Spaces support Windows Cloud Filter `CfApi` via `space-client`, see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md)).

### `.specs/spaces/specs/00-overview.md` → Scope summary (Modify)

Current text:

> | Platforms | `aarch64-apple-darwin`, `{x86_64,aarch64}-unknown-linux-gnu` | Same target matrix and glibc 2.34 floor as `kleya` |

Becomes:

> | Platforms | `aarch64-apple-darwin`, `{x86_64,aarch64}-unknown-linux-gnu` (daemons); plus macOS/iOS File Provider, Android SAF, and Windows `CfApi` via `space-client` for Native Spaces | Core daemon matrix keeps glibc 2.34 floor; see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md) |

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `ItemId` | 32 lowercase hex chars (16 bytes) | Stable file/directory identifier preserved across renames for OS File Provider clients |
> | `SyncAnchor` | 64 lowercase hex chars (`Blake3Digest` of a `jj` `OperationId`) | Incremental enumeration cursor exchanged between OS File Provider adapters and `space-client` |
> | `CLIENT_DIR_PAGE_MAX` | `512` | Maximum entries returned in one `enumerate-dir` page |
> | `CLIENT_CHANGE_PAGE_MAX` | `512` | Maximum item updates/deletes returned in one `enumerate-changes` page |
> | `CLIENT_NOTIFY_DEBOUNCE_MS` | `500` | Coalescing window for server-push working-set notifications |
> | `STAGING_ORPHAN_TTL_SECONDS` | `300` | Age at which an unreferenced file in `--staging-dir` is removed |
> | `MOBILE_CACHE_MAX_MIB` | `256` | Default local encrypted chunk cache cap for embedded mobile clients |
> | `MOBILE_REDB_PAGES_BYTES` | `1_048_576` | Memory limit for `redb` cache pages on mobile extensions (1 MiB) |
> | `MOBILE_HYDRATION_INFLIGHT_MAX` | `4` | Maximum concurrent chunk fetches inside a mobile extension |

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`ItemMeta` & `ItemVersion`** — local client facade item descriptor (`item_id`, `parent_id`, `name`, `kind`: `file` | `dir` | `symlink`, `size`, `mtime_ms`, `version`: `{ content_version, metadata_version }`, `is_materialized`, `conflict_id`) exposed to OS File Provider adapters (see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md)).
> - **`MountProjection`** — optional field `projection` on `attach-grant` (`"full"` default, or `"workspace"` for Native Spaces exporting `ws/<workspace>/` as the mount root), paired with optional `browseable` (`bool`, default `false`).
> - **`ClientEvent`** — server-push notification (`working-set-changed`, `conflict-added`, `proposal-added`, `sync-state-changed`) streamed over `watch-changes` to wake OS File Provider enumerators and companion UI views.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Local scratch (Slice 4) and `/artifacts` (Slice 1) (Add)

> On Native Spaces (`vcs == "native"`), default `LocalScratch` rules also include desktop OS and editor metadata patterns (`**/.DS_Store`, `**/._*`, `**/.Spotlight-V100/`, `**/.Trashes/`, `**/.fseventsd/`, `**/~$*`, `**/.obsidian/workspace.json`) so OS noise stays host-local and never triggers auto-checkpoints; see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md#projected-loopback-nfsv3-mode-linux-and-macos-fallback).

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Modify)

Current text:

>   - macOS (unprivileged): `mount_nfs -o vers=3,proto=ticotsord,port=<S>,mountport=<S>,locallocks,nobrowse,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,nonegnamecache :/<space>/<token> <mountpoint>`. A socket path containing `,` is refused with `Validation` before the command runs, because `mount_nfs` splits options on commas.

Becomes:

>   - macOS (unprivileged): `mount_nfs -o vers=3,proto=ticotsord,port=<S>,mountport=<S>,locallocks,nobrowse,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,nonegnamecache :/<space>/<token> <mountpoint>` (omitting `nobrowse` when `browseable = true` is requested on a Native Space projected mount; see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md#projected-loopback-nfsv3-mode-linux-and-macos-fallback)). A socket path containing `,` is refused with `Validation` before the command runs, because `mount_nfs` splits options on commas.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Mount access control (Add)

Add directly after item 2 (**Single-use export token.**):

> When `attach-grant` sets `projection = "workspace"` on a Native Space, `MNT` returns the file handle of `ws/<workspace>/` in place of `ROOT_INO`, and `LOOKUP("..")` at that handle returns the workspace root handle so callers cannot traverse outside the workspace (see [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md#projected-loopback-nfsv3-mode-linux-and-macos-fallback)).

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Add)

> - **Sandboxed socket and staging overrides (`--socket-dir`, `--staging-dir`):** `kleya-spaced serve --space <name>` accepts optional `--socket-dir <path>` (overriding `<run>/caps/spaces/`) and `--staging-dir <path>` (enabling out-of-band `stage-read` and `commit-write` file transfers for OS File Provider adapters). Both directories MUST be owner-only (`0700`) and reside on local storage; symlink components are rejected with `Validation` (2). When `--staging-dir` is configured on a Native Space, `kleya-spaced` also serves the local-client `SpaceIpcRequest` / `SpaceIpcResponse` operations (`item-get`, `enumerate-dir`, `enumerate-changes`, `stage-read`, `commit-write`, `watch-changes`) specified in [`13-local-clients-and-file-providers.md`](13-local-clients-and-file-providers.md#shared-client-facade-contract-cratesspace-client).

### `.specs/spaces/README.md` → table (Add)

> | [`specs/13-local-clients-and-file-providers.md`](specs/13-local-clients-and-file-providers.md) | Shared `space-client` facade, projected NFSv3, and macOS/Windows/Linux/iOS/Android local filesystem adapters |

### `.specs/architecture-principles.md` → Workspace layout (Modify)

Current text:

> ```text
> │   ├── space-nfs/                   # Spaces pure-Rust loopback MOUNTv3/NFSv3 server + encrypted redb cache
> │   ├── space-daemon/                # `kleya-spaced` binary: Spaces capability daemon + local control IPC
> ```

Becomes:

> ```text
> │   ├── space-nfs/                   # Spaces pure-Rust loopback MOUNTv3/NFSv3 server + encrypted redb cache
> │   ├── space-jj/                    # Spaces embedded jj-lib adapter (default-features = false) over BLAKE3 packlets
> │   ├── space-client/                # Spaces local-client facade (daemon IPC + UniFFI mobile S3-direct mode)
> │   ├── space-daemon/                # `kleya-spaced` binary: Spaces capability daemon + local control IPC
> ```

### `.specs/architecture-principles.md` → Dependency graph (Modify)

Current text:

> ```text
> space-nfs                    -> space-core
> space-s3                     -> space-core
> space-daemon (kleya-spaced)  -> space-core, space-nfs, space-s3, kleya-ipc, kleya-core
> ```

Becomes:

> ```text
> space-nfs                    -> space-core
> space-s3                     -> space-core
> space-jj                     -> space-core (plus jj-lib with default-features = false; zero git crates)
> space-client                 -> space-core, space-s3, space-jj (feature-gated embedded mode; zero space-nfs, zero iroh)
> space-daemon (kleya-spaced)  -> space-core, space-nfs, space-s3, space-jj, kleya-ipc, kleya-core
> ```

### `.specs/architecture-principles.md` → Assumptions and open questions (Modify)

Current text:

> - The CLI and daemons target Linux and macOS (`{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin`). Only the Credential Manager helper runs natively on Windows, invoked from Linux under WSL.

Becomes:

> - The CLI and core daemons target Linux and macOS (`{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin`). `space-client` additionally embeds in-process via UniFFI for iOS and Android Native Space clients, and Track 5 of Native Space local clients adds optional Windows named-pipe support to `kleya-spaced` alongside a `CfApi` adapter (see [`spaces/specs/13-local-clients-and-file-providers.md`](spaces/specs/13-local-clients-and-file-providers.md)).

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify `space-client` against both headless `kleya-spaced` IPC and embedded `S3Direct` mode: `ItemId` stability across local and remote renames, `enumerate_changes` incremental deltas from `OperationId` sync anchors (including `SyncAnchorExpired` after retention pruning), out-of-band `stage_read` / `commit_write` staging cleanup and path-traversal rejection, optimistic concurrency triggering automatic 3-way Markdown merge vs. `NativeConflict` recording, and projected `NFSv3` mounts (`projection = "workspace"`) clamping `..` at the workspace root and routing desktop OS metadata files to `LocalScratch`.

---

## Type changes

```json
{
  "$comment": "Folds into .specs/spaces/specs/canonical-types.schema.json on merge. New: ItemId, SyncAnchor, ItemVersion, ItemMeta, MountProjection, ClientEvent, AttachGrantVariant, ClientIpcRequestVariants, ClientIpcResponseVariants. Changed: SpaceIpcRequest attach-grant branch gains optional projection and browseable.",
  "$defs": {
    "ItemId": {
      "type": "string",
      "pattern": "^[0-9a-f]{32}$"
    },
    "SyncAnchor": {
      "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest",
      "description": "jj OperationId representing the last enumerated workspace state."
    },
    "MountProjection": {
      "type": "string",
      "enum": ["full", "workspace"]
    },
    "ItemVersion": {
      "type": "object",
      "additionalProperties": false,
      "required": ["content_version", "metadata_version"],
      "properties": {
        "content_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "metadata_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "ItemMeta": {
      "type": "object",
      "additionalProperties": false,
      "required": ["item_id", "parent_id", "name", "kind", "size", "mtime_ms", "version", "is_materialized"],
      "properties": {
        "item_id": { "$ref": "#/$defs/ItemId" },
        "parent_id": { "$ref": "#/$defs/ItemId" },
        "name": { "type": "string", "minLength": 1, "maxLength": 255 },
        "kind": { "enum": ["file", "dir", "symlink"] },
        "size": { "type": "integer", "minimum": 0, "maximum": 17179869184 },
        "mtime_ms": { "type": "integer", "minimum": 0 },
        "version": { "$ref": "#/$defs/ItemVersion" },
        "is_materialized": { "type": "boolean" },
        "conflict_id": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        }
      }
    },
    "ClientEvent": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "anchor"],
          "properties": {
            "kind": { "const": "working-set-changed" },
            "anchor": { "$ref": "#/$defs/SyncAnchor" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "conflict_id"],
          "properties": {
            "kind": { "const": "conflict-added" },
            "conflict_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "proposal_id"],
          "properties": {
            "kind": { "const": "proposal-added" },
            "proposal_id": { "$ref": "#/$defs/ProposalId" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "flushing", "pending_files"],
          "properties": {
            "kind": { "const": "sync-state-changed" },
            "flushing": { "type": "boolean" },
            "pending_files": { "type": "integer", "minimum": 0 }
          }
        }
      ]
    },
    "AttachGrantVariant": {
      "$comment": "Replaces the attach-grant branch of SpaceIpcRequest.oneOf on merge (keeping all existing fields and adding projection and browseable).",
      "type": "object",
      "additionalProperties": false,
      "required": ["ipc_version", "kind", "config", "grant", "mlkem768_ciphertext_b64", "sealed_subkeys_b64"],
      "properties": {
        "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
        "kind": { "const": "attach-grant" },
        "config": { "$ref": "#/$defs/SpaceConfig" },
        "grant": { "$ref": "#/$defs/SpaceGrant" },
        "mlkem768_ciphertext_b64": { "type": "string", "minLength": 1452, "maxLength": 1452 },
        "sealed_subkeys_b64": { "type": "string", "minLength": 1 },
        "mountpoint": { "type": ["string", "null"], "minLength": 1, "description": "Without it and without headless, the Space is mounted where it was before on this host, or else at ~/space/<name> of the user who runs the daemon." },
        "headless": { "type": "boolean", "default": false, "description": "Attach without a mount. True together with a mountpoint is invalid." },
        "workspace": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }] },
        "lease_mode": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/LeaseMode" }] },
        "projection": { "$ref": "#/$defs/MountProjection", "default": "full", "description": "Valid as 'workspace' only when workspace is set and SpaceManifest.vcs == 'native'." },
        "browseable": { "type": "boolean", "default": false, "description": "When true on a macOS Native Space projected mount, mount_nfs omits nobrowse." }
      }
    },
    "ClientIpcRequestVariants": {
      "$comment": "Variants appended to SpaceIpcRequest.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "item_id"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "item-get" },
            "item_id": { "$ref": "#/$defs/ItemId" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "parent_id"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "enumerate-dir" },
            "parent_id": { "$ref": "#/$defs/ItemId" },
            "cursor": { "type": ["string", "null"], "maxLength": 256 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "since_anchor"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "enumerate-changes" },
            "since_anchor": { "$ref": "#/$defs/SyncAnchor" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "item_id"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "stage-read" },
            "item_id": { "$ref": "#/$defs/ItemId" },
            "expected_content_version": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "op"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "commit-write" },
            "op": { "enum": ["create", "modify", "move", "delete"] },
            "item_id": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/ItemId" }] },
            "parent_id": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/ItemId" }] },
            "name": { "type": ["string", "null"], "minLength": 1, "maxLength": 255 },
            "kind_type": { "anyOf": [{ "type": "null" }, { "enum": ["file", "dir", "symlink"] }] },
            "base_version": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/ItemVersion" }] },
            "staged_name": { "type": ["string", "null"], "pattern": "^[0-9a-f]{32}$" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "watch-changes" }
          }
        }
      ]
    },
    "ClientIpcResponseVariants": {
      "$comment": "Variants appended to SpaceIpcResponse.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "item"],
          "properties": {
            "kind": { "const": "item" },
            "item": { "$ref": "#/$defs/ItemMeta" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "items", "next_cursor"],
          "properties": {
            "kind": { "const": "dir-page" },
            "items": { "type": "array", "maxItems": 512, "items": { "$ref": "#/$defs/ItemMeta" } },
            "next_cursor": { "type": ["string", "null"], "maxLength": 256 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "updated", "deleted", "next_anchor", "has_more"],
          "properties": {
            "kind": { "const": "changes-page" },
            "updated": { "type": "array", "maxItems": 512, "items": { "$ref": "#/$defs/ItemMeta" } },
            "deleted": { "type": "array", "maxItems": 512, "items": { "$ref": "#/$defs/ItemId" } },
            "next_anchor": { "$ref": "#/$defs/SyncAnchor" },
            "has_more": { "type": "boolean" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": {
            "kind": { "const": "sync-anchor-expired" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "staged_name", "content_version", "size"],
          "properties": {
            "kind": { "const": "staged-read" },
            "staged_name": { "type": "string", "pattern": "^[0-9a-f]{32}$" },
            "content_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "size": { "type": "integer", "minimum": 0 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "item"],
          "properties": {
            "kind": { "const": "write-committed" },
            "item": { "$ref": "#/$defs/ItemMeta" },
            "merged_staged_name": { "type": ["string", "null"], "pattern": "^[0-9a-f]{32}$" },
            "conflict": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/NativeConflict" }] }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "event"],
          "properties": {
            "kind": { "const": "client-event" },
            "event": { "$ref": "#/$defs/ClientEvent" }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

Deliver in five phased tracks:

1. **Projected NFSv3 & desktop scratch patterns (`space-nfs`, `space-daemon`):**
   - Add `projection` handling in `crates/space-nfs/src/server.rs:314` (returning workspace inode on `MNT`) and `crates/space-nfs/src/vfs.rs:936` (clamping `..` at workspace root), plus optional `browseable` toggle in `crates/space-nfs/src/mount.rs:73`.
   - Extend default Native Space `.spaceignore` patterns in `crates/space-core/src/slices.rs:9` with desktop OS junk patterns.
2. **Client facade & staging data plane (`crates/space-client`, `space-daemon`):**
   - Add `ItemId` table in `crates/space-nfs/src/storage.rs` (persisted alongside inodes in encrypted `redb`) and rename-matching heuristics on remote `jj` tree diffs.
   - Add `--socket-dir` and `--staging-dir` CLI options to `crates/space-daemon/src/main.rs` and implement the six `ClientIpcRequest` handlers + server-push `watch-changes` stream.
   - Build `crates/space-client` supporting both daemon IPC transport (`desktop`) and embedded `S3Direct` (`mobile`, UniFFI bindings).
3. **macOS shell (`apps/macos/`):**
   - SwiftUI menu-bar app (`Kleya.app`) + `KleyaFileProvider.appex` (`NSFileProviderReplicatedExtension`) bridging Apple callbacks to `kleya-spaced --headless` over the App Group socket.
4. **Mobile shells (`apps/ios/`, `apps/android/`):**
   - Package `crates/space-client` as an XCFramework (iOS `NSFileProviderReplicatedExtension`) and Android `.so` + Kotlin bindings (`DocumentsProvider` + `WorkManager`).
5. **Windows shell (`apps/windows/`):**
   - Add Windows named-pipe support to `kleya-spaced` and a Rust `CfApi` sync-root provider via `windows-rs`.

---

## Merge plan

1. Merge [`2026-12-27-native_space_storage.md`](2026-12-27-native_space_storage.md) and [`2026-12-27-native_space_workflows.md`](2026-12-27-native_space_workflows.md) first.
2. Create `.specs/spaces/specs/13-local-clients-and-file-providers.md` from the new-page block above and add it to `.specs/spaces/README.md` and `AGENTS.md`.
3. Apply each `Modify` and `Add` block under `Proposed changes` to its canonical page and update each page's `**Date:**` (note: `architecture-principles.md` will already include `space-jj` from `2026-12-27-native_space_storage.md`).
4. Fold `Type changes` into `.specs/spaces/specs/canonical-types.schema.json` (replacing the `attach-grant` branch of `SpaceIpcRequest.oneOf` with `AttachGrantVariant`, and appending `ClientIpcRequestVariants` / `ClientIpcResponseVariants` to `SpaceIpcRequest.oneOf` / `SpaceIpcResponse.oneOf`).
5. Set `**Status:**` in this file to `Merged`, add `**Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, add one `../` to each relative link, and move its entry in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- Native Space local clients do not replace `kleya space mount` for Code Spaces (`git`, `jj`, `both`), which continue to use loopback `NFSv3` and `local-copy`.
- Desktop and mobile UI apps live under `apps/` in this repository (or a sibling repo consuming `crates/space-client`) and are packaged independently of `cargo-dist`'s CLI/daemon archives.

**Decisions**

- *One `space-client` facade across desktop IPC and mobile UniFFI.* **Share item resolution, rename matching, 3-way merge, and semantic VCS logic in Rust across all five platforms.** Prevents drift between macOS, Windows, Linux, iOS, and Android clients.
- *Include projected NFSv3 alongside native OS File Providers.* **Keep a pure-Rust zero-Apple-entitlement mount path for Linux and macOS development/testing.** Unblocks end-to-end testing of hidden-VCS document workspaces immediately without waiting for Apple Developer signing or SwiftUI packaging.

**Open questions**

- *Visual design guidelines.* Should a cross-platform visual `design-guidelines` page (covering macOS menu bar, Windows tray, iOS, and Android screens) be drafted via the `design-guidelines` skill before UI implementation begins?
- *Repository placement for native OS shells.* Should `apps/macos/`, `apps/ios/`, `apps/android/`, and `apps/windows/` live inside the `kleya` monorepo or in a separate client repository depending on `crates/space-client`?
- *Windows CI and release matrix.* Confirm adding Windows targets (`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`) to `.github/workflows/ci.yml` and `cargo-dist` before starting Track 5.
