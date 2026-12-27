# Change: Native Space storage engine (`VcsMode::Native` and embedded `jj-lib` over Kleya packlets)

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** spaces, cli, architecture, testing

Spaces will gain a creation-time mode, `--vcs native` (`VcsMode::Native`), that runs an embedded `jj-lib` engine inside `kleya-spaced` backed directly by Kleya's `BLAKE3` `.spack` packlets, encrypted `redb` local store, and S3 conditional-write records with zero Git repository, zero SHA-1 object graph, and zero external `git` or `jj` CLI binaries. Existing Code Spaces (`git`, `jj`, and `both`) stay unchanged and coexist on the same host and `kleyad` instance.

---

## Motivation

Kleya Spaces currently models version control around a headless Git repository (`repo/.git/objects/`, `packed-refs`, `git worktree`) and shells out to `git` and `jj` CLI binaries through the NFSv3 mount (`RepoTools`). Even `VcsMode::Jj` stores commits, trees, and blobs inside `repo/.git/objects/` via `git_target -> ../../../.git`, duplicates file payloads between workspace `.snap` trees and Git blobs, and requires external `git` 2.48+ and `jj` 0.39+/0.48+ installations on participating hosts.

Non-software-development Spaces — such as a personal knowledge wiki, open-knowledge Markdown vault, and document workspace operated alongside scheduled and event-driven autonomous Nodes — do not sync with GitHub or Git remotes, must not expose `repo/.git` or `.jj/` mechanics to non-technical users, and need `jj`'s rollback, bookmarks, 3-way Markdown merging, and first-class conflict objects across desktops, mobile devices, and serverless Linux Nodes (`local-copy` mode, where Git-backed `jj` is omitted). Implementing `jj-lib`'s pluggable `Backend`, `OpStore`, `OpHeadsStore`, and `SigningBackend` traits directly over `space-core`'s `BLAKE3` chunks, `.spack` packlets, `redb` store, and S3 CAS records eliminates the Git dependency, removes payload duplication, and brings the VCS object layer under Kleya's existing post-quantum and `BLAKE3` security model.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/10-native-spaces.md` | Native Space storage engine, CBOR object model, `jj-lib` backend mapping, native signing, GC reachability, and recovery |
| [`spaces/specs/00-overview.md`](../spaces/specs/00-overview.md) | Document `VcsMode::Native` alongside Code Spaces in goals, system shape (`space-jj`), and scope summary |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `native` to `VcsMode`, `CommitVcs` (`jj`, `git`, `native-jj`), `native_op_id` on `WorkspaceLease`, `native_retention` (`NativeRetentionPolicy`) on `SpaceManifest`, `native-jj` on `CommitAttestation`, `NativeHeadPlan`, native object entities, and Native Space limits |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Clarify that `repo/.git`, `repo/.jj`, and `SSHSIG` commit signing apply to Code Spaces (`git`, `jj`, `both`) and point to `10-native-spaces.md` for `native` |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add `.spack` single-chunk (`0x00`) and chunked-manifest (`0x01`) framing note for native CBOR objects (keeping `CHUNK_MAX_BYTES` unchanged) and `native_objects` reachability to garbage collection |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `--vcs native` and `--op-retention-days` to `kleya space init`, `--native-heads` to `kleya space recover`, and `recover-native-heads` worker request/response rows |
| [`spaces/README.md`](../spaces/README.md) | Index `specs/10-native-spaces.md` |
| [`architecture-principles.md`](../architecture-principles.md) | Add `crates/space-jj` isolated to `space-daemon` (`jj-lib` with `default-features = false`) |
| [`08-testing.md`](../08-testing.md) | Add regression coverage requirements for `space-jj`, native GC reachability, and `VcsMode::Native` |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation in the same delivery: `docs/spaces.md` (section "Native Spaces"), `docs/cli-reference.md` (`--vcs native`), `docs/architecture.md` (`space-jj` crate), and `AGENTS.md` (crate-to-spec map and `spaces/` spec index). Non-mount host compatibility interacts with [`2026-12-26-space_without_mount.md`](2026-12-26-space_without_mount.md) and Git repository import refusal interacts with [`2026-12-26-space_repository.md`](2026-12-26-space_repository.md) once those accepted change specs merge.

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/spaces/specs/10-native-spaces.md` → new page (Add)

> # 10 — Native Spaces (`VcsMode::Native` and Embedded `jj-lib`)
>
> **Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`01-domain-model.md`](01-domain-model.md), [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md), and [`../../architecture-principles.md`](../../architecture-principles.md).
>
> A **Native Space** is a Space created with `kleya space init <name> --vcs native`. It runs an embedded `jj-lib` engine inside `kleya-spaced` (`crates/space-jj`, built with `default-features = false` so no Git library is linked) backed directly by Kleya's `BLAKE3` chunk store, encrypted `.spack` packlets, encrypted local `redb` store, and S3 conditional-write records. Code Spaces (`--vcs git`, `jj`, or `both`) keep their existing `repo/.git` and `repo/.jj` filesystem layout and CLI compatibility; both Space modes run inside `kleya-spaced` and coexist on the same host and `kleyad`.
>
> ---
>
> ## Responsibilities
>
> 1. Implement `jj-lib`'s `Backend`, `OpStore`, `OpHeadsStore`, and `SigningBackend` traits over `space-core` primitives with zero `repo/.git` directory, zero SHA-1 hashes, and zero external `git` or `jj` binaries.
> 2. Deduplicate file payloads across workspace snapshots and `jj` commits by referencing the same `BLAKE3` chunk digests and `ChunkRef` manifests stored in `.spack` packlets.
> 3. Enforce Space grant authority on operation heads: unlimited (`--shared-write`) writers publish to `refs/op_heads/<op_mac>.sealed`, while workspace-scoped writers publish their tip `OperationId` inside `leases/ws-<ws_mac>.sealed`.
> 4. Keep commit signing inside `kleya-spaced` using per-(workspace, epoch) hybrid `mldsa65-ed25519` `CommitSigningCert` keys without invoking `ssh-keygen` or writing `allowed_signers`.
> 5. Integrate native object reachability and bookmark retention rules into `kleya space gc` and `kleya space recover`.
>
> ---
>
> ## Creation-time mode and slice layout
>
> `VcsMode::Native` is recorded once in `SpaceManifest.vcs` (`manifest.sealed`) and cannot be toggled on an existing Space. On attach, `kleya-spaced` selects its VCS engine from `SpaceManifest.vcs`:
>
> | `SpaceManifest.vcs` | VCS engine in `kleya-spaced` | Mount root contents |
> |---|---|---|
> | `git`, `jj`, `both` (Code Space) | Filesystem repository sync (`contributions/` + `publication/`, shelling out to `git`/`jj`) | `repo/` (`.git/`, `.jj/`), `ws/<ws>/`, `artifacts/`, `shared/` |
> | `native` (Native Space) | Embedded `space-jj` (`jj-lib` over `redb` + `.spack` + S3 CAS) | No `repo/` directory; internal `jj` state lives in `redb` and S3. Mounts expose `ws/<ws>/`, `artifacts/`, `shared/` |
>
> A Native Space creates no `repo/.git`, no `repo/.jj`, no `ws/<ws>/.jj/`, and no `ws/<ws>/.git` files. `create_repository`, `correct_config`, and `RepoTools` never run for a Native Space. Git-only repository import commands (when enabled) exit `2` (`ConfigInvalid`) on a Native Space because Native Spaces do not host Git repositories.
>
> ---
>
> ## `jj-lib` storage trait mapping
>
> ```text
>   jj-lib (space-jj, default-features = false)
>     ├── Backend       ──▶ NativeCommitObject / NativeTreeObject (canonical CBOR in .spack)
>     │                     + FileId = Blake3Digest (Inline / SingleChunk / Chunked manifest)
>     │                     read_file streams via ChunkHydrator (LRU → P2P → S3 Range GET)
>     ├── OpStore       ──▶ NativeOperationObject / NativeViewObject (canonical CBOR in .spack)
>     ├── OpHeadsStore  ──▶ Unlimited grant: refs/op_heads/<op_mac>.sealed (OpHeadRecord)
>     │                     Limited grant:   leases/ws-<ws_mac>.sealed (WorkspaceLease.native_op_id)
>     ├── SigningBackend──▶ Memory-only CommitSigningCert (mldsa65-ed25519) + CommitAttestation
>     └── IndexStore    ──▶ jj-lib DefaultIndexStore (host-local under <state_dir>/<space>/jj-index/)
> ```
>
> ### Domain-separated object identifiers (`BLAKE3`) and `.spack` chunk framing
>
> Every `jj-lib` identifier in a Native Space is a 32-byte `BLAKE3` digest (`64` lowercase hex characters). All `.spack` chunks keep the existing `CHUNK_MAX_BYTES` (`262_144`) uncompressed size ceiling (`PackletIndexEntry.uncompressed_len` stays unchanged):
>
> - **Single-chunk native CBOR object** (when `1 + len(domain_tag) + len(cbor) <= CHUNK_MAX_BYTES`): stored as one `.spack` chunk whose plaintext is `b"\x00" || domain_tag || canonical_cbor(obj)`. The object's ID is `blake3::hash(chunk_plaintext)`.
> - **Chunked native CBOR object** (when `1 + len(domain_tag) + len(cbor) > CHUNK_MAX_BYTES`, up to `NATIVE_OBJECT_BYTES_MAX = 4_194_304` total bytes): `domain_tag || canonical_cbor(obj)` is split into deterministic `<= CHUNK_MAX_BYTES` slices stored as ordinary `.spack` chunks (`Vec<ChunkRef>`), and the object's root chunk plaintext is `b"\x01" || domain_tag || canonical_cbor(Vec<ChunkRef>)` (which fits well within `CHUNK_MAX_BYTES`). The object's ID is `blake3::hash(root_chunk_plaintext)`.
>
> | Object kind | `jj-lib` ID type | Domain tag / plaintext framing | Storage unit (`<= CHUNK_MAX_BYTES` per `.spack` chunk) |
> |---|---|---|---|
> | File payload (`<= 64 KiB`) | `FileId` | Raw plaintext bytes (`blake3::hash(bytes)`) | Single chunk in `.spack` (or inline via `NativeFileRef::inline` if `<= INLINE_FILE_BYTES_MAX`) |
> | File payload (`> 64 KiB`) | `FileId` | `blake3::hash(canonical_cbor(Vec<ChunkRef>))` (same digest as `InodePayload::Chunked.manifest_blake3`) | Manifest CBOR chunk + FastCDC data chunks in `.spack` (`NativeFileRef::chunked`) |
> | Symlink target | `SymlinkId` | `blake3::hash(b"kleya-native-symlink-v1\0" \|\| target_utf8)` | Inline in `NativeTreeEntry.symlink_target` (max 4,096 bytes) |
> | Directory tree | `TreeId` | `domain_tag = b"kleya-native-tree-v1\0"` (`0x00` inline or `0x01` `Vec<ChunkRef>`) | Single chunk or chunked manifest in `.spack` (reassembled max `NATIVE_OBJECT_BYTES_MAX`) |
> | Commit | `CommitId` | `domain_tag = b"kleya-native-commit-v1\0"` (`0x00` inline or `0x01` `Vec<ChunkRef>`) | Single chunk or chunked manifest in `.spack` (reassembled max `NATIVE_OBJECT_BYTES_MAX`) |
> | Repository view | `ViewId` | `domain_tag = b"kleya-native-view-v1\0"` (`0x00` inline or `0x01` `Vec<ChunkRef>`) | Single chunk or chunked manifest in `.spack` (reassembled max `NATIVE_OBJECT_BYTES_MAX`) |
> | Operation | `OperationId` | `domain_tag = b"kleya-native-op-v1\0"` (`0x00` inline or `0x01` `Vec<ChunkRef>`) | Single chunk or chunked manifest in `.spack` (reassembled max `NATIVE_OBJECT_BYTES_MAX`) |
>
> Because every `.spack` chunk stores the exact byte sequence hashed by its digest and never exceeds `CHUNK_MAX_BYTES`, `blake3(plaintext) == digest` and all existing `.spack` / `ChunkHydrator` / P2P `FETCH_CHUNKS` / S3 `Range GET` limits hold unchanged across file chunks, chunk manifests, and native VCS objects. Readers validate the leading framing byte (`0x00` or `0x01`), the expected `domain_tag`, and the `NATIVE_OBJECT_BYTES_MAX` ceiling before decoding CBOR. Storing commits, trees, views, and operations inside `.spack` packlets gives them the same `ChaCha20-Poly1305` encryption, `key_id` key-generation rotation, P2P hydration, and local encrypted LRU caching as file data without adding new S3 object formats or per-object `PUT` amplification.
>
> ### Zero payload duplication with `EncryptedLocalStore`
>
> Because `FileId` for a regular file equals the `Blake3Digest` of its single chunk or FastCDC `ChunkRef` manifest already stored on the `redb` inode after a flush (or computed during a flush), snapshotting a workspace into a `jj` commit reuses the exact chunk digests without re-reading or re-uploading unchanged file payloads. Writes to `Backend` and `OpStore` stage new chunks in the local encrypted `redb` object buffer (0 ms WAN latency, offline-safe) and upload them in `.spack` packlets before updating `refs/op_heads/` or `leases/ws-<ws_mac>.sealed`.
>
> ### `Backend::read_file` sparse streaming
>
> `read_file` resolves `FileId` through the local encrypted store first, then through `ChunkHydrator` (local NVMe LRU → ranked `kleya/space/1` peers → S3 `Range GET`). For `Chunked` files, `read_file` fetches chunks lazily as the caller reads (bounded by `HYDRATION_FILE_INFLIGHT_MAX`), so reading metadata or partial slices never downloads multi-gigabyte attachments.
>
> ### `OpHeadsStore` and authority separation
>
> - **Unlimited writers (`--shared-write`):** `OpHeadsStore::get_op_heads` reads verified `refs/op_heads/<op_mac>.sealed` records (merged with local unpublished heads via `space_core::shared::merge_heads`). `OpHeadsStore::update_op_heads` uploads all newly created `.spack` packlets first, publishes new `OpHeadRecord`s with `If-None-Match: "*"`, retracts replaced head records, and broadcasts `ControlFrame::AnnounceOpHeads` over `kleya/space/1`.
> - **Workspace-scoped writers (limited `SpaceGrant`):** Cannot write `refs/op_heads/`. Instead, their `OpHeadsStore` records their active tip `OperationId` in `WorkspaceLease.native_op_id` on each confirmed flush of `leases/ws-<ws_mac>.sealed`, after uploading all referenced `.spack` packlets. Other hosts discover the workspace's commits and proposed bookmarks by listing `leases/`, verifying the lease under [Authority of stored records](03-sparse-storage-and-s3.md#authority-of-stored-records), and loading the `OperationId` directly from `.spack` via `space-jj`.
> - **Causal ordering invariant:** Every `.spack` packlet holding a `NativeOperationObject`, its `NativeViewObject`, and all newly created `NativeCommitObject`, `NativeTreeObject`, manifest, and file chunks MUST be confirmed in S3 before the `OpHeadRecord` or `WorkspaceLease` referencing that `OperationId` is written.
>
> ### Host-local `IndexStore`
>
> `jj-lib`'s `DefaultIndexStore` resides under `<state_dir>/<space>/jj-index/` (mode `0700`), outside the mount and excluded from S3 uploads. Values in `jj-index/` hold only commit/change topology and operation pointers (no file plaintext). Removing `jj-index/` loses no data; `kleya-spaced` rebuilds it from `refs/op_heads/` and `.spack` on next attach.
>
> ### Native hybrid commit signing
>
> When `SpaceConfig.commit_signing` is `true`, `space-jj` registers a `jj-lib` `SigningBackend` backed by the daemon's active per-(workspace, epoch) `CommitSigningCert` key in `Zeroizing` RAM:
>
> - Signing computes `payload_blake3 = blake3::hash(unsigned_commit_cbor)`, produces a `HybridSignature` (`mldsa65-ed25519`) embedded directly in `NativeCommitObject.signature` (tagged with `cert_id`), and journals a matching `CommitAttestation` (`vcs = "native-jj"`, `sshsig_blake3 = null`) under `commits/sigs/<payload_mac>.sealed` using the same offline-journal and revocation rules as Code Spaces.
> - Verification (`kleya space verify-commit <space> <rev>`) checks `CommitSigningCert` chain validity against `SpaceId` and `SpaceAccess`, checks `CommitAttestation` storage time against certificate validity and revocation, and verifies the hybrid signature directly without calling `ssh-keygen`.
>
> ---
>
> ## Non-mount host compatibility (serverless and container Nodes)
>
> On Linux hosts that cannot mount NFSv3 (such as ECS Fargate or Lambda MicroVMs running in local-copy mode), a Native Space runs without skipping `jj`: because `space-jj` keeps all VCS objects inside the encrypted local store and S3 packlets, the host disk contains only the leased workspace's working files (no `.jj/` or `.git/` directory to reconcile). The daemon's sync pass ingests file changes into `redb`, snapshots them into `space-jj`, uploads `.spack` packlets, and advances `WorkspaceLease.native_op_id`.
>
> ---
>
> ## Garbage collection and history retention
>
> For a Native Space, `kleya space gc` extends step 3–4 of [Garbage collection](03-sparse-storage-and-s3.md#garbage-collection) with a native `OpStore` reachability walk before deleting unreferenced `.spack` packlets:
>
> 1. **Roots of reachability:**
>    - All verified `refs/op_heads/<op_mac>.sealed` records (each naming an `OperationId`).
>    - Every verified `WorkspaceLease.native_op_id` and every `QuarantineRecord` snapshot.
>    - Every `SliceRoot` snapshot (for `artifacts/` and `shared/`).
> 2. **Operation and bookmark retention (`NativeRetentionPolicy` in `SpaceManifest`):**
>    - All commits, trees, manifests, and chunks reachable from any current bookmark in the live `View` are retained indefinitely until the bookmark is deleted.
>    - Operations in the `op_log` DAG whose `timestamp` is younger than `op_log_retention_days` (default `NATIVE_OP_RETENTION_DAYS_DEFAULT = 90`, bounded by `NATIVE_OP_RETENTION_DAYS_MAX = 3_650`) and their referenced `View`s, `Commit`s, `Tree`s, and chunks are retained so whole-Space rollback remains complete across the retention window.
>    - Unreferenced operations older than `op_log_retention_days` whose commits are not reachable from any live bookmark are pruned by rewriting a compacted shallow root boundary (bounded by `NATIVE_GC_OPS_SCAN_MAX` per run) and allowing their unreferenced `.spack` packlets older than `GC_RETENTION_SECONDS` to be deleted.
> 3. **Fail-closed safety:** When walking a chunked native object (leading byte `0x01`), GC adds both the manifest chunk and every referenced `ChunkRef` chunk to the collected set. If any reachable `Operation`, `View`, `Commit`, `Tree`, or chunk manifest is missing, fails its `BLAKE3` digest check, or fails decryption, `kleya space gc` stops immediately with `GcStopped` (exit `74`) and deletes nothing more.
>
> ---
>
> ## Recovery
>
> `kleya space recover <name>` checks every verified `refs/op_heads/<op_mac>.sealed` record and `WorkspaceLease.native_op_id` in a Native Space for completeness (every reachable `Operation`, `View`, `Commit`, `Tree`, manifest, and file chunk present in stored `.spack` packlets). When one or more `refs/op_heads/` records fail verification or completeness, `kleya space recover <name> --native-heads` runs a two-phase worker workflow mirroring `--shared`:
>
> 1. **Plan (`WorkerRequest::RecoverNativeHeads` with `apply = null`):** `kleya-spaced worker` checks every `refs/op_heads/<op_mac>.sealed` record, walks parent operations for each incomplete head to propose the newest complete ancestor `OperationId` (`NativeHeadPlan`), and returns `WorkerResponse::RecoverNativeHeadsPlan { heads, plan_digest }` (or `ok` if all heads already pass).
> 2. **Confirm:** `kleya` prints each failing head, its reason, and its proposed replacement ancestor (or removal if no complete ancestor exists) and asks for confirmation on stderr (default no; declining or non-interactive exits `10`).
> 3. **Locked apply (`WorkerRequest::RecoverNativeHeads` with `apply = plan_digest`):** `kleya-spaced worker` acquires and renews `refs/git_lock.sealed`, recomputes the plan, verifies the recomputed `plan_digest` matches `apply` (failing with `Io` / `74` if anything changed), publishes each replacement `OpHeadRecord` and removes each replaced broken record conditionally, re-verifies completeness of every resulting head post-write, and returns `WorkerResponse::NativeHeadsRecovered { replaced, removed }`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `jj-lib` continues to expose pluggable `Backend`, `OpStore`, `OpHeadsStore`, and `SigningBackend` traits when compiled with `default-features = false` (no `git` feature).
> - Canonical CBOR serialization of `NativeCommitObject`, `NativeTreeObject`, `NativeViewObject`, and `NativeOperationObject` is deterministic across targets (`aarch64-apple-darwin`, `{x86_64,aarch64}-unknown-linux-gnu`, Windows, iOS, Android).
>
> **Decisions**
>
> - *Packlet-backed `jj` objects instead of 1-object-per-PUT S3.* **Store `jj` commits, trees, views, operations, and file chunks inside `.spack` packlets.** Preserves 0 ms offline local writes, avoids S3 request amplification for small Markdown notes, reuses `ChaCha20-Poly1305` + `key_id` rotation and P2P hydration, and eliminates double storage between workspace snapshots and commits.
> - *Creation-time `VcsMode::Native` instead of a runtime toggle.* **Fix `vcs` in `SpaceManifest` at `kleya space init`.** Switching a Space between SHA-1 Git objects and BLAKE3 native `jj` objects in place would invalidate commit IDs, lease snapshots, and GC invariants; running both Space modes side by side on one `kleyad` avoids migration hazards.
> - *Isolate `jj-lib` in `crates/space-jj`.* **Depend on `jj-lib` (`default-features = false`) only from `crates/space-jj`, linked only into `space-daemon` (and mobile client libraries).** Keeps `kleya-core`, `kleya-cli`, `kleyad`, and `space-core` free of `jj-lib` 0.x API churn and Git crate dependencies.
> - *Limited writers publish `native_op_id` inside `WorkspaceLease`.* **Reuse existing lease authority and epoch fencing for workspace-scoped Nodes.** Avoids granting autonomous agents write access to `refs/op_heads/` while eliminating the Git ref contribution bridge (`refs/remotes/space/*`).
> - *Keep `DefaultIndexStore` local and unencrypted.* **Rebuild commit-graph indexes locally from `OpStore`.** Index files hold only opaque `BLAKE3` IDs and graph topology (zero document text) and rebuilding avoids synchronizing mutable binary index files over S3.
>
> **Open questions**
>
> - *`jj-lib` crate license and `cargo-deny` audit.* Verify every transitive dependency of `jj-lib` with `default-features = false` passes `cargo deny check` and workspace `unsafe_code = "forbid"` (our own crates remain `#![forbid(unsafe_code)]`; third-party crates follow existing `deny.toml` rules) before opening the first implementation PR.
> - *One-way Git export.* Should `kleya space export --git <dest>` be part of the initial Native Space delivery or a follow-up change spec?

### `.specs/spaces/specs/00-overview.md` → Goals (Modify)

Current text:

> 1. Present one logical directory tree (`repo/`, `ws/`, `artifacts/`, `shared/`) across macOS and Linux hosts with sub-millisecond local metadata lookups.

Becomes:

> 1. Present one logical directory tree (`repo/`, `ws/`, `artifacts/`, `shared/` for Code Spaces; `ws/`, `artifacts/`, `shared/` without `repo/` for Native Spaces) across macOS and Linux hosts with sub-millisecond local metadata lookups.

### `.specs/spaces/specs/00-overview.md` → System shape (Modify)

Current text:

> - **`space-daemon` (`kleya-spaced`)** wires `space-core`, `space-nfs`, `space-s3`, and `kleya-ipc` into the headless per-Space daemon, keeping `iroh`, EC2 provisioning, and interactive CLI UX strictly outside the binary.

Becomes:

> - **`space-jj`** implements `jj-lib` (`default-features = false`, zero Git crates) storage and signing traits directly over `space-core` packlets, encrypted `redb`, and S3 CAS records for Native Spaces ([`10-native-spaces.md`](10-native-spaces.md)).
> - **`space-daemon` (`kleya-spaced`)** wires `space-core`, `space-nfs`, `space-s3`, `space-jj`, and `kleya-ipc` into the headless per-Space daemon, keeping `iroh`, EC2 provisioning, and interactive CLI UX strictly outside the binary.

### `.specs/spaces/specs/00-overview.md` → Scope summary (Modify)

Current text:

> | VCS support | Jujutsu (`jj workspace`) and Git (`git worktree`) | Headless `repo/` store + leased `ws/<name>/` checkouts + hybrid `mldsa65-ed25519` unattended commit signing |

Becomes:

> | VCS support | Code Spaces: Jujutsu (`jj workspace`) and Git (`git worktree`); Native Spaces: embedded `jj-lib` (`--vcs native`) | Code Spaces use headless `repo/` + `ws/<name>/`; Native Spaces store BLAKE3 `jj` objects directly in `.spack` packlets with zero Git dependency (see [`10-native-spaces.md`](10-native-spaces.md)) |

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Modify)

Current text:

> | `VcsMode` | `jj` \| `git` \| `both` | Enabled version-control workspace integrations |

Becomes:

> | `VcsMode` | `jj` \| `git` \| `both` \| `native` | Enabled version-control mode (`jj`, `git`, `both` for Code Spaces; `native` for embedded `jj-lib` over Kleya packlets) |

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

Add to the named limits table:

> | `CommitVcs` | `jj` \| `git` \| `native-jj` | VCS engine recorded on a `CommitAttestation` (`native-jj` for Native Spaces) |
> | `NATIVE_OBJECT_BYTES_MAX` | `4_194_304` | Largest decompressed `NativeCommitObject`, `NativeTreeObject`, `NativeViewObject`, or `NativeOperationObject` CBOR payload (4 MiB) |
> | `NATIVE_TREE_ENTRIES_MAX` | `100_000` | Maximum entries in one `NativeTreeObject` |
> | `NATIVE_OP_RETENTION_DAYS_DEFAULT` / `MAX` | `90` / `3_650` | Default and maximum rolling `op_log` retention window for `kleya space gc` in a Native Space |
> | `NATIVE_GC_OPS_SCAN_MAX` | `100_000` | Maximum operations walked in one `kleya space gc` run on a Native Space |
> | `NATIVE_BOOKMARKS_MAX` | `4_096` | Maximum simultaneous bookmarks in one `NativeViewObject` |

Compile-time assertions in `space-core::limits` verify `CHUNK_MAX_BYTES < NATIVE_OBJECT_BYTES_MAX`, `NATIVE_OBJECT_BYTES_MAX <= PACKLET_TARGET_BYTES`, and `NATIVE_OP_RETENTION_DAYS_DEFAULT <= NATIVE_OP_RETENTION_DAYS_MAX` (leaving all existing `.spack` and `CHUNK_*` limits and assertions unchanged).

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

Current text:

> - **`SpaceManifest`** — root metadata decrypted from `manifest.sealed` in S3: `version` (`1`), `space_id`, `space_name`, `root_public_key` (`HybridSigningPublicKey` whose `BLAKE3` digest equals `space_id`), `vcs` (`VcsMode`), `created_at`, `key_check_b64` (AEAD verification tag), `default_ignore` patterns, `store_copies` (up to `STORE_COPIES_MAX` `StoreCopyWindow` entries, normally empty), and root `signature` (`HybridSignature`). It contains no wrapped private key material.

Becomes:

> - **`SpaceManifest`** — root metadata decrypted from `manifest.sealed` in S3: `version` (`1`), `space_id`, `space_name`, `root_public_key` (`HybridSigningPublicKey` whose `BLAKE3` digest equals `space_id`), `vcs` (`VcsMode`), optional `native_retention` (`NativeRetentionPolicy`, valid only when `vcs == "native"`), `created_at`, `key_check_b64` (AEAD verification tag), `default_ignore` patterns, `store_copies` (up to `STORE_COPIES_MAX` `StoreCopyWindow` entries, normally empty), and root `signature` (`HybridSignature`). It contains no wrapped private key material.

Current text:

> - **`WorkspaceLease`** — persistent S3 CAS record decrypted from `leases/ws-<ws_mac>.sealed` carrying `space_id`, `workspace`, nullable `holder` (`IrohEndpointId`, `null` when released), nullable `holder_public_key` (`HybridSigningPublicKey`), monotonic `epoch` (`u64 >= 1`), `mode` (`optimistic` or `strict`), `root_snapshot` (`Blake3Digest`), `vcs` (`jj`, `git`, or `both`), `updated_at`, `signer_public_key`, optional `grant`, and `signature`.

Becomes:

> - **`WorkspaceLease`** — persistent S3 CAS record decrypted from `leases/ws-<ws_mac>.sealed` carrying `space_id`, `workspace`, nullable `holder` (`IrohEndpointId`, `null` when released), nullable `holder_public_key` (`HybridSigningPublicKey`), monotonic `epoch` (`u64 >= 1`), `mode` (`optimistic` or `strict`), `root_snapshot` (`Blake3Digest`), `vcs` (`jj`, `git`, `both`, or `native`), optional `native_op_id` (`Blake3Digest`, set only when `vcs == "native"` to name the workspace's latest committed `OperationId`), `updated_at`, `signer_public_key`, optional `grant`, and `signature`.

Current text:

> - **`CommitSigningCert` & `CommitAttestation`** — operator- or `SpaceGrant`-attested per-(workspace, epoch) commit-signing certificate (`cert_id`, `space_id`, `workspace`, `epoch`, `holder`, `author`, `commit_public_key`, `issued_at`, `expires_at`, `signer_public_key`, optional `grant`, `signature`) and detached post-quantum `mldsa65-ed25519` commit attestation (`space_id`, `workspace`, `epoch`, `cert_id`, `vcs`, `payload_blake3`, `sshsig_blake3`, optional `commit_id`, `created_at`, `signature` by `commit_public_key`) pairing with the subkey's OpenSSH `SSHSIG` on unattended `git` and `jj` commits.

Becomes:

> - **`CommitSigningCert` & `CommitAttestation`** — operator- or `SpaceGrant`-attested per-(workspace, epoch) commit-signing certificate (`cert_id`, `space_id`, `workspace`, `epoch`, `holder`, `author`, `commit_public_key`, `issued_at`, `expires_at`, `signer_public_key`, optional `grant`, `signature`) and detached post-quantum `mldsa65-ed25519` commit attestation (`space_id`, `workspace`, `epoch`, `cert_id`, `vcs` (`CommitVcs`), `payload_blake3`, nullable `sshsig_blake3`, optional `commit_id`, `created_at`, `signature` by `commit_public_key`) pairing with the subkey's OpenSSH `SSHSIG` on unattended `git` and `jj` commits (`sshsig_blake3` is `null` when `vcs == "native-jj"`).

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`NativeRetentionPolicy`** — optional field `native_retention` on `SpaceManifest` (valid only when `vcs == "native"`) setting `op_log_retention_days` (`1..=NATIVE_OP_RETENTION_DAYS_MAX`, default `NATIVE_OP_RETENTION_DAYS_DEFAULT`).
> - **`NativeFileRef`, `NativeTreeEntry`, `NativeTreeObject`, `NativeCommitObject`, `NativeViewObject`, & `NativeOperationObject`** — canonical CBOR objects stored inside `.spack` packlets (single-chunk `0x00` up to `CHUNK_MAX_BYTES`, or `0x01` `Vec<ChunkRef>` manifest up to `NATIVE_OBJECT_BYTES_MAX`) and addressed by domain-separated `BLAKE3` digests for `VcsMode::Native` Spaces (see [`10-native-spaces.md`](10-native-spaces.md)).
> - **`NativeHeadPlan`** — per-head repair plan entry (`key`, `op_id`, `reason`, `replacement_op_id`, `replacement_timestamp_ms`, `head_etag`) returned by `WorkerRequest::RecoverNativeHeads` (`apply = null`) during `kleya space recover --native-heads`.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Responsibilities (Modify)

Current text:

> 2. Maintain a headless backing repository under `repo/` shared by all workspaces under `ws/<workspace>/`.

Becomes:

> 2. Maintain a headless backing repository under `repo/` shared by all workspaces under `ws/<workspace>/` for Code Spaces (`git`, `jj`, `both`). Native Spaces (`native`) omit `repo/` and follow [`10-native-spaces.md`](10-native-spaces.md).

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Directory layout and slice routing (Add)

Add directly after the first paragraph:

> The `repo/.git/` and `repo/.jj/` layouts and Git/Jujutsu CLI integration rules on this page apply to Code Spaces (`vcs` is `git`, `jj`, or `both`). Native Spaces (`vcs` is `native`) store `jj` objects directly inside `.spack` packlets and `redb` with no `repo/` directory; see [`10-native-spaces.md`](10-native-spaces.md).

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (`git` and `jj`) (Add)

> For Native Spaces (`vcs == "native"`), commit signing and `kleya space verify-commit` run directly inside `space-jj` using `CommitSigningCert` and `CommitAttestation` (`vcs = "native-jj"`, `sshsig_blake3 = null`) without `SSHSIG`, `allowed_signers`, or `ssh-keygen`; see [`10-native-spaces.md`](10-native-spaces.md#native-hybrid-commit-signing).

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Chunking, Packlets and at-rest encryption (Add)

Add directly after the `.spack` bullet under item 2 (**Remote S3 payload encryption**):

> In a Native Space (`SpaceManifest.vcs == "native"`), `.spack` packlets keep `PackletIndexEntry.uncompressed_len <= CHUNK_MAX_BYTES` (`262_144`) unchanged and store `NativeTreeObject`, `NativeCommitObject`, `NativeViewObject`, and `NativeOperationObject` using a 1-byte framing prefix: `b"\x00" || domain_tag || canonical_cbor(obj)` for objects fitting within `CHUNK_MAX_BYTES`, or `b"\x01" || domain_tag || canonical_cbor(Vec<ChunkRef>)` referencing `<= CHUNK_MAX_BYTES` data chunks for objects up to `NATIVE_OBJECT_BYTES_MAX` (`4_194_304`), alongside raw `Vec<ChunkRef>` file manifests (`canonical_cbor(chunks)`). Every stored chunk still verifies `blake3(plaintext) == digest` identically; see [`10-native-spaces.md`](10-native-spaces.md#domain-separated-object-identifiers-blake3-and-spack-chunk-framing).

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Garbage collection (Add)

Add after step 4 of Garbage collection:

> In a Native Space (`SpaceManifest.vcs == "native"`), step 4 also walks every verified `refs/op_heads/<op_mac>.sealed` record and `WorkspaceLease.native_op_id` through `NativeOperationObject -> NativeViewObject -> NativeCommitObject -> NativeTreeObject -> FileId` and adds all reachable object and file chunks (within `NativeRetentionPolicy` and all live bookmarks) to the collected chunk set, as specified in [`10-native-spaces.md`](10-native-spaces.md#garbage-collection-and-history-retention).

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space init <name> --bucket <bucket> [--prefix <prefix>] [--endpoint-url <url>] [--region <r>]
>                  [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>]
>                  [--vcs git|jj|both] [--cache-max-gib <n>] [--no-commit-signing]
>                  [--author-name <name> --author-email <email>]
> ```

Becomes:

> ```text
> kleya space init <name> --bucket <bucket> [--prefix <prefix>] [--endpoint-url <url>] [--region <r>]
>                  [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>]
>                  [--vcs git|jj|both|native] [--op-retention-days <n>] [--cache-max-gib <n>] [--no-commit-signing]
>                  [--author-name <name> --author-email <email>]
> ```

Current text:

> ```text
> kleya space recover <name> [--copied | --ws <ws> [--mark <epoch>:<updated_at>:<root_snapshot>] [--accept-loss]
>                            | --shared [--mark <slice>:<seq>:<updated_at>:<root_snapshot>]... [--accept-loss]
>                            | --lost-record [--dry-run] [--revoked <endpoint_id>@<time>]... [--keep <endpoint_id>]...]
> ```

Becomes:

> ```text
> kleya space recover <name> [--copied | --ws <ws> [--mark <epoch>:<updated_at>:<root_snapshot>] [--accept-loss]
>                            | --shared [--mark <slice>:<seq>:<updated_at>:<root_snapshot>]... [--accept-loss]
>                            | --native-heads
>                            | --lost-record [--dry-run] [--revoked <endpoint_id>@<time>]... [--keep <endpoint_id>]...]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> `--vcs native` initializes a [Native Space](10-native-spaces.md) backed by embedded `jj-lib` over Kleya packlets. `--op-retention-days <n>` sets `SpaceManifest.native_retention.op_log_retention_days` (`1..=NATIVE_OP_RETENTION_DAYS_MAX`, default `90`) and is refused with `ConfigInvalid` (2) when `--vcs` is not `native`.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Recovery (Modify)

Current text:

> | `recover-lease` with `apply` null | `recover-plan`; `ok` if the stored lease already passes |
> | `recover-lease` with the confirmed plan in `apply` | `lease-recovered` once a lease is written and checked; `ok` if the stored lease passes after all; `error` with code `io` if the plan no longer holds or the check after the write fails |

Becomes:

> | `recover-lease` with `apply` null | `recover-plan`; `ok` if the stored lease already passes |
> | `recover-lease` with the confirmed plan in `apply` | `lease-recovered` once a lease is written and checked; `ok` if the stored lease passes after all; `error` with code `io` if the plan no longer holds or the check after the write fails |
> | `recover-native-heads` with `apply` null | `recover-native-heads-plan` with a `NativeHeadPlan` for each failing `refs/op_heads/` record and `plan_digest`; `ok` if all heads pass |
> | `recover-native-heads` with `plan_digest` in `apply` | `native-heads-recovered` once replacement heads are written under `refs/git_lock.sealed` and verified complete; `ok` if all heads pass after all; `error` with code `io` if the plan no longer holds or the post-write completeness check fails |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Recovery (Add)

> **`kleya space recover <name> --native-heads`** repairs failing or incomplete `refs/op_heads/<op_mac>.sealed` records in a Native Space via `kleya-spaced worker` (`recover-native-heads`) using the same plan-confirm-recheck sequence under `refs/git_lock.sealed` as `--shared`; see [`10-native-spaces.md`](10-native-spaces.md#recovery). On Code Spaces (`vcs != "native"`), `--native-heads` exits `2` (`ConfigInvalid`). In `kleya space gc`, `kleya-spaced worker` automatically runs the native `OpStore` reachability walk when `SpaceManifest.vcs == "native"`.

### `.specs/spaces/README.md` → table (Add)

> | [`specs/10-native-spaces.md`](specs/10-native-spaces.md) | Native Spaces (`VcsMode::Native`): embedded `jj-lib` over BLAKE3 `.spack` packlets, native signing, GC, and recovery |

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
> space-daemon (kleya-spaced)  -> space-core, space-nfs, space-s3, space-jj, kleya-ipc, kleya-core
> ```

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify Native Spaces (`VcsMode::Native`) end-to-end without `git` or `jj` binaries in `PATH`: initializing `--vcs native`, writing files into a workspace, verifying `FileId` chunk deduplication between `redb` inodes and `NativeTreeObject`s, publishing shared `OpHeadRecord`s from an unlimited writer and `WorkspaceLease.native_op_id` from a workspace-scoped Node, verifying native `mldsa65-ed25519` commit signatures without `ssh-keygen`, confirming `kleya space gc` retains all live bookmarks and operations within `op_log_retention_days` while stopping fail-closed on any missing/corrupt native object, and recovering an incomplete operation head with `kleya space recover --native-heads`.

---

## Type changes

```json
{
  "$comment": "Folds into .specs/spaces/specs/canonical-types.schema.json on merge. Changed: VcsMode, CommitAttestation, SpaceManifest, WorkspaceLease; WorkerRequest and WorkerResponse gain recover-native-heads variants. New: CommitVcs, NativeRetentionPolicy, NativeFileRef, NativeTreeEntry, NativeTreeObject, NativeCommitObject, NativeViewObject, NativeOperationObject, NativeHeadPlan, NativeWorkerRequestVariants, NativeWorkerResponseVariants.",
  "$defs": {
    "VcsMode": {
      "type": "string",
      "enum": ["jj", "git", "both", "native"]
    },
    "CommitVcs": {
      "type": "string",
      "enum": ["jj", "git", "native-jj"]
    },
    "CommitAttestation": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "version",
        "space_id",
        "workspace",
        "epoch",
        "cert_id",
        "vcs",
        "payload_blake3",
        "sshsig_blake3",
        "created_at",
        "signature"
      ],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "epoch": { "type": "integer", "minimum": 1 },
        "cert_id": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "vcs": { "$ref": "#/$defs/CommitVcs" },
        "payload_blake3": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "sshsig_blake3": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ],
          "description": "BLAKE3 of the OpenSSH SSHSIG PEM for git/jj commits; null when vcs == 'native-jj'."
        },
        "commit_id": {
          "anyOf": [
            { "type": "null" },
            { "type": "string", "pattern": "^[0-9a-f]{40,128}$" }
          ]
        },
        "created_at": { "type": "integer", "minimum": 0 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      },
      "if": {
        "required": ["vcs"],
        "properties": { "vcs": { "const": "native-jj" } }
      },
      "then": { "properties": { "sshsig_blake3": { "type": "null" } } },
      "else": {
        "properties": {
          "sshsig_blake3": {
            "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
          }
        }
      }
    },
    "NativeRetentionPolicy": {
      "type": "object",
      "additionalProperties": false,
      "required": ["op_log_retention_days"],
      "properties": {
        "op_log_retention_days": { "type": "integer", "minimum": 1, "maximum": 3650 }
      }
    },
    "SpaceManifest": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "version",
        "space_id",
        "space_name",
        "root_public_key",
        "vcs",
        "created_at",
        "key_check_b64",
        "default_ignore",
        "store_copies",
        "signature"
      ],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "space_name": { "$ref": "#/$defs/SpaceName" },
        "root_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "vcs": { "$ref": "#/$defs/VcsMode" },
        "native_retention": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/NativeRetentionPolicy" }],
          "description": "Valid only when vcs == 'native'; defaults to 90 days when omitted on a Native Space."
        },
        "created_at": { "type": "integer", "minimum": 0 },
        "key_check_b64": { "type": "string", "minLength": 1 },
        "default_ignore": {
          "type": "array",
          "items": { "type": "string", "minLength": 1 }
        },
        "store_copies": {
          "type": "array",
          "maxItems": 16,
          "items": { "$ref": "#/$defs/StoreCopyWindow" }
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "WorkspaceLease": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "workspace", "holder", "holder_public_key", "epoch", "mode", "vcs", "root_snapshot", "updated_at", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "holder": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
          ]
        },
        "holder_public_key": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/HybridSigningPublicKey" }]
        },
        "epoch": { "type": "integer", "minimum": 1 },
        "mode": { "$ref": "#/$defs/LeaseMode" },
        "vcs": { "$ref": "#/$defs/VcsMode" },
        "root_snapshot": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "native_op_id": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ],
          "description": "Latest committed jj OperationId for this workspace when vcs == 'native'."
        },
        "updated_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      },
      "if": {
        "required": ["holder"],
        "properties": { "holder": { "type": "null" } }
      },
      "then": { "properties": { "holder_public_key": { "type": "null" } } },
      "else": { "properties": { "holder_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" } } }
    },
    "NativeFileRef": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "data_b64"],
          "properties": {
            "kind": { "const": "inline" },
            "data_b64": { "type": "string", "maxLength": 1368 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "blake3", "size"],
          "properties": {
            "kind": { "const": "single-chunk" },
            "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "size": { "type": "integer", "minimum": 1, "maximum": 65536 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "manifest_blake3", "size"],
          "properties": {
            "kind": { "const": "chunked" },
            "manifest_blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "size": { "type": "integer", "minimum": 65537, "maximum": 17179869184 }
          }
        }
      ]
    },
    "NativeTreeEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "kind"],
      "properties": {
        "name": { "type": "string", "minLength": 1, "maxLength": 255 },
        "kind": { "enum": ["file", "executable", "symlink", "tree"] },
        "file": { "$ref": "#/$defs/NativeFileRef" },
        "tree_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "symlink_target": { "type": "string", "maxLength": 4096 }
      }
    },
    "NativeTreeObject": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "entries"],
      "properties": {
        "version": { "const": 1 },
        "entries": {
          "type": "array",
          "maxItems": 100000,
          "items": { "$ref": "#/$defs/NativeTreeEntry" }
        }
      }
    },
    "NativeCommitObject": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "parents", "root_tree", "change_id", "description", "author", "committer", "timestamp_ms"],
      "properties": {
        "version": { "const": 1 },
        "parents": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
        },
        "root_tree": {
          "type": "array",
          "minItems": 1,
          "description": "Single TreeId when resolved; odd-length alternating (adds/removes) list for jj first-class conflict trees.",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
        },
        "change_id": { "type": "string", "pattern": "^[0-9a-f]{32}$" },
        "description": { "type": "string", "maxLength": 65536 },
        "author": { "$ref": "#/$defs/AuthorIdentity" },
        "committer": { "$ref": "#/$defs/AuthorIdentity" },
        "timestamp_ms": { "type": "integer", "minimum": 0 },
        "cert_id": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "signature": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/HybridSignature" }]
        }
      }
    },
    "NativeViewObject": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "head_ids", "bookmarks", "wc_commits"],
      "properties": {
        "version": { "const": 1 },
        "head_ids": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
        },
        "bookmarks": {
          "type": "object",
          "maxProperties": 4096,
          "additionalProperties": {
            "type": "array",
            "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        },
        "wc_commits": {
          "type": "object",
          "additionalProperties": {
            "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
          }
        }
      }
    },
    "NativeOperationObject": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "parents", "view_id", "description", "timestamp_ms", "workspace"],
      "properties": {
        "version": { "const": 1 },
        "parents": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
        },
        "view_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "description": { "type": "string", "maxLength": 4096 },
        "timestamp_ms": { "type": "integer", "minimum": 0 },
        "workspace": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }]
        }
      }
    },
    "NativeHeadPlan": {
      "type": "object",
      "description": "Repair entry for one failing refs/op_heads/<op_mac>.sealed record in a Native Space.",
      "additionalProperties": false,
      "required": ["key", "op_id", "reason", "replacement_op_id", "replacement_timestamp_ms", "head_etag"],
      "properties": {
        "key": { "type": "string", "minLength": 1 },
        "op_id": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "reason": {
          "enum": ["time", "multipart", "grant", "invalid", "incomplete", "revoked"]
        },
        "replacement_op_id": {
          "description": "Newest complete ancestor OperationId, or null if no complete ancestor exists and the broken head is removed.",
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "replacement_timestamp_ms": { "type": ["integer", "null"], "minimum": 0 },
        "head_etag": { "type": "string", "minLength": 1 }
      }
    },
    "NativeWorkerRequestVariants": {
      "$comment": "Variants appended to WorkerRequest.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "description": "Plan or apply Native Space refs/op_heads/ recovery. The grant in authority is not limited to workspaces.",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "authority", "apply"],
          "properties": {
            "kind": { "const": "recover-native-heads" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "authority": { "$ref": "#/$defs/WorkerLockAuthority" },
            "apply": {
              "description": "Null to compute a plan. Otherwise plan_digest from recover-native-heads-plan; the worker writes under refs/git_lock.sealed only if its recomputed plan has the same digest.",
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            }
          }
        }
      ]
    },
    "NativeWorkerResponseVariants": {
      "$comment": "Variants appended to WorkerResponse.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "description": "Reply to recover-native-heads with apply null when at least one head record fails.",
          "additionalProperties": false,
          "required": ["kind", "heads", "plan_digest"],
          "properties": {
            "kind": { "const": "recover-native-heads-plan" },
            "heads": {
              "type": "array",
              "minItems": 1,
              "items": { "$ref": "#/$defs/NativeHeadPlan" }
            },
            "plan_digest": {
              "description": "BLAKE3 digest of the canonical CBOR of heads.",
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
            }
          }
        },
        {
          "type": "object",
          "description": "Reply to recover-native-heads with apply set once replacement heads are written and verified complete.",
          "additionalProperties": false,
          "required": ["kind", "replaced", "removed"],
          "properties": {
            "kind": { "const": "native-heads-recovered" },
            "replaced": {
              "type": "array",
              "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
            },
            "removed": {
              "type": "array",
              "items": { "type": "string", "minLength": 1 }
            }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

Deliver in four pull requests:

1. **Domain types and limits (`space-core`):**
   - Extend `VcsMode` (`Native`) and `CommitVcs` (`NativeJj`) in `crates/space-core/src/model/identifiers.rs:586`.
   - Add `native_retention` to `SpaceManifest` and `native_op_id` to `WorkspaceLease` in `crates/space-core/src/model/records.rs:441` and `crates/space-core/src/model/records.rs:552` (defaulting `None` with `#[serde(default, skip_serializing_if = "Option::is_none")]` so existing signed CBOR payloads stay bit-for-bit unchanged).
   - Add `NATIVE_*` bounds and compile-time assertions in `crates/space-core/src/limits.rs`, plus CBOR codecs for `Native*Object` in a new module `crates/space-core/src/native.rs`.
2. **Embedded `jj-lib` adapter (`crates/space-jj`):**
   - Add `crates/space-jj` to workspace `Cargo.toml`, depending on `space-core` and `jj-lib` (`default-features = false`).
   - Implement `KleyaBackend` (`jj_lib::backend::Backend`), `KleyaOpStore` (`jj_lib::op_store::OpStore`), `KleyaOpHeadsStore` (`jj_lib::op_heads_store::OpHeadsStore`), and `KleyaSigningBackend` (`jj_lib::signing::SigningBackend`) backed by a trait `NativeChunkPort` implemented by `space-daemon` over `EncryptedLocalStore` + `ChunkHydrator` + `PackletBuilder`.
   - Unit-test round-trip commits, trees, conflicts, op merges, and sparse file reads in memory using `space_core::fakes::MemoryObjectStore`.
3. **Daemon strategy dispatch (`space-daemon`):**
   - Split VCS sync in `crates/space-daemon/src/service/attach.rs` (`mount_attached`, `load_settings`) into `VcsEngine::Code` vs. `VcsEngine::Native`. When `Native`, skip `create_repository` and `correct_config` (`crates/space-daemon/src/contributions/apply.rs:694`), skip `repo/.git` and `repo/.jj` skeleton creation in `crates/space-nfs/src/vfs.rs:543`, and wire `space-jj` into flush and shared publication.
   - Extend `crates/space-daemon/src/gc.rs` and `crates/space-daemon/src/recover.rs` with native `OpStore` reachability and `--native-heads` recovery.
4. **CLI surface (`kleya-cli`):**
   - Add `Native` to `VcsModeArg` in `crates/kleya-cli/src/clap_args.rs:353`, add `--op-retention-days` to `SpaceInitArgs`, and reject `kleya space import` on Native Spaces.

---

## Merge plan

1. Create `.specs/spaces/specs/10-native-spaces.md` from the new-page block above and add it to `.specs/spaces/README.md` and `AGENTS.md`.
2. Apply each `Modify` and `Add` block under `Proposed changes` to its canonical page and set each updated page's `**Date:**` to the merge date.
3. Fold the `Type changes` `$defs` into `.specs/spaces/specs/canonical-types.schema.json` (appending `NativeWorkerRequestVariants` and `NativeWorkerResponseVariants` to `WorkerRequest.oneOf` and `WorkerResponse.oneOf`).
4. Set `**Status:**` in this file to `Merged`, add `**Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, update its relative links by adding one `../`, and move its entry in `.specs/README.md` from `Proposed` to `Merged`.

---

## Assumptions and open questions

**Assumptions**

- All four specs in the Native Spaces series (`2026-12-27-native_space_storage.md`, `2026-12-27-native_space_workflows.md`, `2026-12-27-native_space_delegated_grants.md`, `2026-12-27-native_space_local_clients.md`) share `VcsMode::Native` as defined here and merge in dependency order starting with this spec.
- Existing `VcsMode::Git`, `VcsMode::Jj`, and `VcsMode::Both` Spaces remain compatible without data migration.

**Decisions**

- *Foundation spec first.* **Separate the storage engine from workflows, delegated grants, and desktop/mobile adapters.** Lets `crates/space-jj`, GC reachability, and S3 wire types land and stabilize before CLI/UI workflows and File Provider shells build on them.
- *Canonical CBOR inside `.spack` packlets.* **Reuse Kleya's packlet framing rather than inventing a new S3 object format.** Keeps key rotation, `Range GET`, P2P chunk hydration, and causal flush ordering uniform across Code and Native Spaces.

**Open questions**

- *`jj-lib` dependency audit.* Does `jj-lib` with `default-features = false` introduce any crate rejected by `deny.toml` or any platform-specific build issue on `aarch64-apple-darwin` and `{x86_64,aarch64}-unknown-linux-gnu`? Verify in PR 2 before merging `crates/space-jj`.
- *One-way Git export.* Should `kleya space export --git <dir>` ship alongside Native Spaces or as a separate change spec?
