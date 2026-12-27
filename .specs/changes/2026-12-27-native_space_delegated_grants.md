# Change: Delegated worker grants for unattended scheduled and event-driven Nodes

**Status:** Proposed · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Target:** spaces, cli, testing

Spaces will support root-signed `DelegatedIssuer` certificates that authorize a designated coordinator host (such as an always-on scheduler or webhook dispatcher) to mint short-lived, workspace-scoped `SpaceGrant`s for ephemeral autonomous Nodes while the Space owner's machine is offline. A delegated issuer can never hold the Space root key, never grant `--shared-write`, never rotate keys, and never revoke the owner; revoking the issuer immediately ends every grant it signed.

---

## Motivation

Today, every `SpaceGrant` must be signed directly by the Space's root `HybridSigningPublicKey` (`KeyEnvelope`), which stays exclusively on the owner's workstation. That security boundary works when a human interactively runs `kleya launch --space` or `kleya space attach --node`, but it breaks autonomous event-driven and scheduled workflows — for example, a Space that spins up a Node at 3:00 AM on an incoming email webhook or a daily cron trigger while the owner's laptop is closed.

Sharing the root `KeyEnvelope` with an always-on server would collapse Space security: a compromised coordinator could revoke the owner, rotate keys, or issue unlimited `--shared-write` grants. Introducing a bounded `DelegatedIssuer` delegation chain (`root -> DelegatedIssuer -> SpaceGrant -> worker Node`) preserves root-key isolation, works across both Native Spaces and Code Spaces, and composes cleanly with `shared/claims/` deduplication and pooled worker workspaces (`ws/agent-<role>` or `ws/worker-1..N`).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| Adds `.specs/spaces/specs/12-delegated-grants.md` | `DelegatedIssuer` certificate model, verification rules, revocation cascade, `InstallDelegatedIssuer` delivery, informational `issuers/` index, subkey delivery, and pooled event-trigger pattern |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `WorkspacePattern`, `DelegatedIssuer`, `DelegatedIssuerInfo`, `issuer_cert` field on `SpaceGrant`, delegated verification note, and delegation limits |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add informational `issuers/<issuer_mac>.sealed` to S3 encryption/anonymization/prefix layout (`SPACE_LAYOUT_NAMES`) and extend stored-record authority and access-record revocation rules to cover delegated grants |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Describe delegated `SpaceGrant` enrollment, peer greeting verification, and bounded subkey re-wrapping |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `kleya space issuer <grant\|list\|revoke>` commands, `InstallDelegatedIssuer` IPC delivery, and unmounted worker `issuer-*` requests |
| [`spaces/README.md`](../spaces/README.md) | Index `specs/12-delegated-grants.md` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `issuer` to `kleya space` subcommand lists and `--json`/confirmation output conventions |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `issuer` to the `Spaces (local)` row |
| [`08-testing.md`](../08-testing.md) | Add regression coverage for delegated grant verification, scope limits, `issuers/` listing/cleanup, `InstallDelegatedIssuer`, and issuer revocation cascade |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation in the same delivery: `docs/spaces.md` (section "Scheduled and event-driven Nodes"), `docs/cli-reference.md`, and `docs/architecture.md`.

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/spaces/specs/12-delegated-grants.md` → new page (Add)

> # 12 — Delegated Worker Grants for Autonomous Nodes
>
> **Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`01-domain-model.md`](01-domain-model.md), [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md#authority-of-stored-records), and [`04-mesh-and-credentials.md`](04-mesh-and-credentials.md#key-management-and-spacegrant-enrollment).
>
> A `DelegatedIssuer` lets the holder of a Space's root key authorize a designated coordinator host to mint short-lived, workspace-scoped `SpaceGrant`s for ephemeral worker Nodes without ever copying the Space's root `KeyEnvelope` or Master Key off the owner's machine.
>
> ---
>
> ## Responsibilities
>
> 1. Restrict delegated grants to explicit workspace lists or prefixes, a bounded TTL, and workspace-scoped writer or reader roles (never `--shared-write` and never root operations).
> 2. Verify the full root-to-issuer-to-worker hybrid signature chain (`ML-DSA-65 + Ed25519`) and revocation state on every S3 record and `kleya/space/1` handshake.
> 3. Cascade issuer revocation immediately: revoking the coordinator endpoint in `access.signed` invalidates every worker `SpaceGrant` that issuer ever signed for writes after `revoked_at`.
> 4. Allow the coordinator to deliver current-generation domain subkeys (`SpaceDomainKeys`, never the Master Key) to newly launched worker Nodes via `ML-KEM-768` encapsulation.
>
> ---
>
> ## `DelegatedIssuer` certificate and constraints
>
> The owner's machine signs a `DelegatedIssuer` with the Space root key (`record_tag = "delegated-issuer"`, `HybridSignature`) binding:
>
> - `issuer_endpoint` (`IrohEndpointId`) and `issuer_public_key` (`HybridSigningPublicKey`) of the coordinator host.
> - `allowed_workspaces`: non-empty list (at most `DELEGATED_WORKSPACES_MAX = 32`) of exact `WorkspaceName` values or prefix patterns (`<prefix>-*`, e.g. `agent-email-*` or `worker-*`) that minted grants may target. Empty list is rejected (`Validation`); `--shared-write` is never delegatable.
> - `allowed_roles`: subset of `["writer", "reader"]` (non-empty).
> - `max_grant_ttl_hours`: `1..=DELEGATED_GRANT_TTL_HOURS_MAX` (`24`). Every minted grant MUST satisfy `expires_at - issued_at <= max_grant_ttl_hours * 3600` and `expires_at <= issuer.expires_at`.
> - `issued_at`, `expires_at` (`<= DELEGATED_ISSUER_TTL_DAYS_MAX = 90` days from `issued_at`), `key_id`, and `revocations` (listing every `MemberRevocation` of `issuer_endpoint` or everybody in the access record of `key_id`, following the exact rule of `SpaceGrant.revocations`).
>
> `DelegatedIssuer` certificates carry **depth 1 only**: a delegated issuer cannot sign another `DelegatedIssuer`.
>
> ---
>
> ## Verification chain and revocation cascade
>
> A `SpaceGrant` may carry an optional `issuer_cert` (`DelegatedIssuer`):
>
> - **When `issuer_cert` is absent (`null`):** `SpaceGrant.signature` MUST verify directly against `SpaceManifest.root_public_key` (existing behavior).
> - **When `issuer_cert` is present:**
>   1. `issuer_cert.signature` MUST verify against `SpaceManifest.root_public_key`, with `issuer_cert.space_id == grant.space_id`.
>   2. `SpaceGrant.signature` MUST verify against `issuer_cert.issuer_public_key`.
>   3. `grant.workspaces` MUST be non-empty (`<= GRANT_WORKSPACES_MAX`), and every workspace in `grant.workspaces` MUST match at least one entry in `issuer_cert.allowed_workspaces`.
>   4. `grant.role` MUST appear in `issuer_cert.allowed_roles`.
>   5. `issuer_cert.issued_at <= grant.issued_at < grant.expires_at <= issuer_cert.expires_at`, and `grant.expires_at - grant.issued_at <= issuer_cert.max_grant_ttl_hours * 3600`.
>   6. **Revocation checks (Rule 5 and live admission):** Both `grant` (for `grant.member` and everybody) AND `issuer_cert` (for `issuer_cert.issuer_endpoint` and everybody) MUST pass against `SpaceAccess.revocations`. If either `grant.member` or `issuer_cert.issuer_endpoint` is revoked by an entry not listed in its own `revocations`, the earlier `revoked_at` ends the grant immediately.
>
> Because `issuer_cert` travels inside the signed `SpaceGrant` (which is embedded in `PeerPresence`, `WorkspaceLease`, `ClaimRecord`, and `kleya/space/1` greetings), every Space member and `kleya space gc` / `recover` worker verifies delegated grants offline from `SpaceManifest` and `access.signed` with zero extra S3 lookups.
>
> ---
>
> ## Issuer provisioning, delivery, and informational index
>
> 1. **Obtaining `issuer_public_key`:** For a paired coordinator Node (`--node <handle>`), `kleya space issuer grant` forwards `SpaceIpcRequest::EnrollInfo` to the coordinator's `kleya-spaced` over existing `CoreFrame::CapabilityControl` (`kleya/core/1`, zero `kleyad` changes) to retrieve `(IrohEndpointId, HybridSigningPublicKey)` — the coordinator's signing private key never leaves the coordinator. For offline provisioning (`--member <endpoint_id> --public-key <json-or-file> --output`), `kleya` reads the supplied `HybridSigningPublicKey` and writes the signed `DelegatedIssuer` JSON to stdout instead of contacting the coordinator.
> 2. **Signing and informational S3 copy (`issuers/<issuer_mac>.sealed`):** After stderr confirmation (default no), `kleya` reads the current `access.signed`, signs `DelegatedIssuer` with the Space root key, and stores an informational root-signed copy at `issuers/<issuer_mac>.sealed` (`<issuer_mac> = hex(blake3::keyed_hash(&k_name, b"issuer\0" || issuer_endpoint_hex))`, sealed under `k_obj_root` as a `SealedEnvelope<DelegatedIssuer>`) via `kleya-spaced worker` (`issuer-put`).
> 3. **Delivery to coordinator (`SpaceIpcRequest::InstallDelegatedIssuer`):** For online provisioning (`--node`), `kleya` delivers the signed `DelegatedIssuer` to the coordinator's `kleya-spaced` via `SpaceIpcRequest::InstallDelegatedIssuer` forwarded over `CoreFrame::CapabilityControl`. The coordinator verifies `space_id`, `issuer_endpoint`, `issuer_public_key`, and root signature before storing the certificate in its `0600` local issuer state.
> 4. **Listing (`kleya space issuer list`):** `kleya-spaced worker` (`issuer-list`) lists `issuers/*.sealed` (up to `DELEGATED_ISSUERS_MAX = 256`), verifies each `DelegatedIssuer` against `SpaceManifest.root_public_key`, and reports each entry's status (`active`, `expired`, or `revoked` against `access.signed`) as `DelegatedIssuerInfo` so even idle coordinators remain visible from any workstation holding the root key.
> 5. **Revocation (`kleya space issuer revoke`):** Runs the full `kleya space revoke` revocation and key-rotation flow in `access.signed` (which cryptographically invalidates the coordinator and every grant it minted), then removes `issuers/<issuer_mac>.sealed` via `kleya-spaced worker` (`issuer-delete`). Cryptographic enforcement never depends on `issuers/<issuer_mac>.sealed` existing or being deleted: `SpaceGrant.issuer_cert` + `access.signed` revocations remain the sole authority.
>
> ---
>
> ## Subkey delivery without the Master Key
>
> A coordinator host holding a `DelegatedIssuer` is itself a Space member receiving current-generation `SpaceDomainKeys` (`k_obj_root`, `k_wire_psk`, `k_name`, `k_local_root`, plus older `k_obj_root`s from `SpaceAccess.details`) via its own `AttachGrant` and `KeyDelivery` entries in `access.signed`. It **never** holds the Space Master Key or root signing private key.
>
> When the coordinator spins up an ephemeral worker Node on a schedule or event trigger:
>
> 1. The coordinator queries `EnrollInfo` from the worker Node's `kleya-spaced` over `kleya/core/1`.
> 2. The coordinator signs a bounded `SpaceGrant` (embedding its `issuer_cert` and naming the current `key_id` and `revocations`) using `issuer_public_key`'s private half.
> 3. The coordinator encapsulates its current `SpaceDomainKeys` + `root_public_key` + scoped S3 credentials under the worker's `mlkem768_encaps_key` and sends `AttachGrant`.
> 4. If the owner revokes the coordinator (`kleya space revoke <space> --member <issuer_endpoint>` or `kleya space issuer revoke <space> --member <issuer_endpoint>`), `access.signed` rotates to a new `key_id` without a delivery for the coordinator, immediately invalidating both the coordinator and every worker grant it minted.
>
> ---
>
> ## Event-driven and scheduled worker pattern
>
> To stay within `GRANT_WORKSPACES_MAX` (64) and `LEASE_MARKS_MAX` (4,096) across thousands of scheduled runs or incoming emails, coordinators use **pooled worker workspaces** rather than creating a new permanent workspace per event:
>
> 1. **Deduplicate via `shared/claims/`:** Before starting work on an event (e.g. incoming message ID `<msg-id>` or cron tick `daily-2026-12-27`), the worker or coordinator creates `shared/claims/<event-id>` exclusively (`If-None-Match: "*"`). Only one worker wins; a crashed worker's claim lapses with its short-lived grant.
> 2. **Lease a pooled workspace:** The coordinator issues a short-lived grant (e.g. 1–2 hours) for one slot from a fixed pool (`ws/agent-email-1..N`, `ws/agent-cron-1..N`).
> 3. **Commit and release:** The worker writes its output (in a Native Space, an append-only commit + `proposal-submit`; in a Code Space, a branch contribution), flushes `WorkspaceLease`, releases the lease, and terminates.
> 4. **Integrate:** An unlimited (`--shared-write`) Integrator (either the owner's device on wake or a separate dedicated Integrator Node) ingests the contribution/proposal onto `live` and leaves the pooled workspace clean for the next event.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - The coordinator host protects its `issuer_public_key` private half at rest using the host's native keystore or `0600` key file, and runs with a separate OS trust boundary from untrusted worker Nodes.
>
> **Decisions**
>
> - *Depth-1 delegation only.* **Forbid chained `DelegatedIssuer` certificates.** Keeps verification constant-time, bounds `SpaceGrant` serialized size, and makes revocation reasoning unambiguous.
> - *Never delegate `--shared-write`.* **Require `allowed_workspaces` to be non-empty and never authorize `SliceRoot` or `OpHeadRecord` writes via a delegated grant.** Prevents a compromised scheduler from rewriting shared history or modifying `shared/` outside `claims/`.
> - *Embed `issuer_cert` inside `SpaceGrant` with a strictly informational `issuers/` index.* **Enforce authorization purely from `SpaceGrant.issuer_cert` + `access.signed`, while keeping root-signed `issuers/<issuer_mac>.sealed` copies only for `kleya space issuer list`.** Every verifier already reads `SpaceGrant` and `access.signed` so zero extra S3 `GET`s occur during `gc`, `recover`, or peer handshakes, while operators can still audit idle issuers from any workstation with the root key.
> - *Deliver `DelegatedIssuer` over existing `CoreFrame::CapabilityControl` (`InstallDelegatedIssuer`).* **Reuse `EnrollInfo` and `CapabilityControl` without changing `kleyad`.** Keeps the coordinator's private signing key on the coordinator and preserves zero-knowledge isolation in `kleyad`.
> - *Pooled worker workspaces over per-event workspaces.* **Reuse fixed workspace names (`worker-1..N`) and track per-event ids in `shared/claims/`.** Prevents unbounded growth of `leases/` and `lease-marks.json` over months of scheduled runs.
>
> **Open questions**
>
> - *Separate coordinator identity vs. Integrator Node.* Should a single always-on home server hold both a `DelegatedIssuer` (for spawning worker Nodes) and a `--shared-write` grant (for auto-applying `inbox/**` proposals), or should the CLI warn when both roles target the same `IrohEndpointId`?

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `WorkspacePattern` | `^([a-z0-9][a-z0-9_-]{0,62}\|[a-z0-9][a-z0-9_-]{0,60}-\*)$` (max 63 bytes, excludes `repo`, `artifacts`, `shared`) | Exact `WorkspaceName` or `<prefix>-*` pattern allowed in `DelegatedIssuer.allowed_workspaces` |
> | `DELEGATED_WORKSPACES_MAX` | `32` | Maximum workspace names or `<prefix>-*` patterns in one `DelegatedIssuer` |
> | `DELEGATED_GRANT_TTL_HOURS_MAX` | `24` | Maximum lifetime of a `SpaceGrant` signed by a `DelegatedIssuer` |
> | `DELEGATED_ISSUER_TTL_DAYS_MAX` | `90` | Maximum lifetime of a `DelegatedIssuer` certificate |
> | `DELEGATED_ISSUERS_MAX` | `256` | Maximum `issuers/*.sealed` records listed in one `issuer-list` response |

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Modify)

Current text:

> For member-signed S3 records (`PeerPresence`, `WorkspaceLease`, `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `GitRefLock`, `QuarantineRecord`, `ClaimRecord`), verifiers require either `grant = null` with `BLAKE3(signer_public_key) == space_id` (root signer) or a root-signed `SpaceGrant` matching `space_id`, `member`, `signer_public_key`, and (for mutating records) `role == "writer"` and allowed `workspaces`.

Becomes:

> For member-signed S3 records (`PeerPresence`, `WorkspaceLease`, `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `GitRefLock`, `QuarantineRecord`, `ClaimRecord`), verifiers require either `grant = null` with `BLAKE3(signer_public_key) == space_id` (root signer) or a `SpaceGrant` (signed directly by the root key, or by a root-signed `DelegatedIssuer` carried in `issuer_cert` for non-shared workspace records) matching `space_id`, `member`, `signer_public_key`, and (for mutating records) `role == "writer"` and allowed `workspaces`.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

Current text:

> - **`SpaceGrant`** — root-signed capability (`HybridSignature`) issued to a `member` (`IrohEndpointId` owned by that host's `kleyad`) and binding `member_public_key` (`HybridSigningPublicKey` generated in `kleya-spaced` RAM), authorizing `role` (`writer` or `reader`), allowed `workspaces` (empty on `writer` grants authorizes all workspaces; non-empty restricts mutations to listed workspaces), `issued_at`, `expires_at`, `key_id`, which names the generation that was current when the grant was signed, and `revocations`, which lists the revocations of this member and of everybody in the access record of that generation by their `key_id`. The list is empty unless the member was revoked before or a lost record was replaced. An optional `site` (`SiteLabel`) names the network location of the member. It is covered by the root signature and never affects authorization. A `BLAKE3`-derived domain subkey bundle accompanies enrollment only over an encrypted channel.

Becomes:

> - **`SpaceGrant`** — capability (`HybridSignature`) signed either by the Space root key or by a root-signed `DelegatedIssuer` (carried in optional `issuer_cert`) issued to a `member` (`IrohEndpointId` owned by that host's `kleyad`) and binding `member_public_key` (`HybridSigningPublicKey` generated in `kleya-spaced` RAM), authorizing `role` (`writer` or `reader`), allowed `workspaces` (empty on root-signed `writer` grants authorizes all workspaces; non-empty restricts mutations to listed workspaces and is mandatory on delegated grants), `issued_at`, `expires_at`, `key_id`, which names the generation that was current when the grant was signed, and `revocations`, which lists the revocations of this member and of everybody in the access record of that generation by their `key_id`. The list is empty unless the member was revoked before or a lost record was replaced. An optional `site` (`SiteLabel`) names the network location of the member. It is covered by the signature and never affects authorization. A `BLAKE3`-derived domain subkey bundle accompanies enrollment only over an encrypted channel.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

> - **`DelegatedIssuer`** — root-signed depth-1 delegation certificate (`version`, `space_id`, `issuer_endpoint`, `issuer_public_key`, `allowed_workspaces`, `allowed_roles`, `max_grant_ttl_hours`, `issued_at`, `expires_at`, `key_id`, `revocations`, `signature`) authorizing a coordinator host to mint workspace-scoped `SpaceGrant`s without holding the Space root key (see [`12-delegated-grants.md`](12-delegated-grants.md)).
> - **`DelegatedIssuerInfo`** — summary row returned by `kleya space issuer list [--json]` (`issuer_endpoint`, `node`, `allowed_workspaces`, `allowed_roles`, `max_grant_ttl_hours`, `issued_at`, `expires_at`, `key_id`, `status`: `active` | `expired` | `revoked`).

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Chunking, Packlets and at-rest encryption (Modify)

Current text:

>    - **Control records** (`manifest.sealed`, `roots/*.sealed`, `peers/*.sealed`, `leases/*.sealed`, `commits/certs/*.sealed`, `commits/sigs/*.sealed`, `refs/op_heads/*.sealed`, `refs/claims/*.sealed`, `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize as `SealedEnvelope` JSON/CBOR documents (32-byte `salt_b64` + 12-byte `nonce_b64` + `key_id`) so workspace names, slice pointers, peer addresses, lease holders, commit certificates, claims, and `jj` operation IDs remain ciphertext in S3.

Becomes:

>    - **Control records** (`manifest.sealed`, `roots/*.sealed`, `peers/*.sealed`, `issuers/*.sealed`, `leases/*.sealed`, `commits/certs/*.sealed`, `commits/sigs/*.sealed`, `refs/op_heads/*.sealed`, `refs/claims/*.sealed`, `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize as `SealedEnvelope` JSON/CBOR documents (32-byte `salt_b64` + 12-byte `nonce_b64` + `key_id`) so workspace names, slice pointers, peer addresses, delegated issuers, lease holders, commit certificates, claims, and `jj` operation IDs remain ciphertext in S3.

Current text:

> 3. **Remote S3 object-key anonymization (`k_name`).** `blake3::keyed_hash(&k_name, token.as_bytes())` maps `<workspace>`, `<endpoint_id>`, `<op_id>`, `<cert_id>`, `<payload_blake3>`, `claim\0<name>` for the `<name>` of a claim, and `<workspace>:<fenced_epoch>:<holder>` to 64-char lowercase hex tokens in S3 paths (`leases/ws-<ws_mac>.sealed`, `peers/<endpoint_mac>.sealed`, `refs/op_heads/<op_mac>.sealed`, `refs/claims/<claim_mac>.sealed`, `commits/certs/<cert_mac>.sealed`, `commits/sigs/<payload_mac>.sealed`, `quarantine/<quarantine_mac>.sealed`), preventing bucket listings from leaking project structure, epoch numbers, certificate digests, or topology.

Becomes:

> 3. **Remote S3 object-key anonymization (`k_name`).** `blake3::keyed_hash(&k_name, token.as_bytes())` maps `<workspace>`, `<endpoint_id>`, `issuer\0<endpoint_id>` for an informational issuer record, `<op_id>`, `<cert_id>`, `<payload_blake3>`, `claim\0<name>` for the `<name>` of a claim, and `<workspace>:<fenced_epoch>:<holder>` to 64-char lowercase hex tokens in S3 paths (`leases/ws-<ws_mac>.sealed`, `peers/<endpoint_mac>.sealed`, `issuers/<issuer_mac>.sealed`, `refs/op_heads/<op_mac>.sealed`, `refs/claims/<claim_mac>.sealed`, `commits/certs/<cert_mac>.sealed`, `commits/sigs/<payload_mac>.sealed`, `quarantine/<quarantine_mac>.sealed`), preventing bucket listings from leaking project structure, epoch numbers, certificate digests, or topology.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Modify)

Current text:

> ```text
> ├── peers/<endpoint_mac>.sealed               # SealedEnvelope<PeerPresence>
> ├── leases/ws-<ws_mac>.sealed                 # SealedEnvelope<WorkspaceLease> (If-Match ETag)
> ```

Becomes:

> ```text
> ├── peers/<endpoint_mac>.sealed               # SealedEnvelope<PeerPresence>
> ├── issuers/<issuer_mac>.sealed               # Informational SealedEnvelope<DelegatedIssuer> (root-signed)
> ├── leases/ws-<ws_mac>.sealed                 # SealedEnvelope<WorkspaceLease> (If-Match ETag)
> ```

Current text:

> **Empty prefix.** A prefix is empty if no object has a name of the layout above directly below it: `manifest.sealed`, `access.signed`, or anything under `access-held/`, `roots/`, `peers/`, `leases/`, `refs/`, `grants/`, `commits/`, `quarantine/`, `snapshots/` or `packlets/`. These names are the constant `SPACE_LAYOUT_NAMES`.

Becomes:

> **Empty prefix.** A prefix is empty if no object has a name of the layout above directly below it: `manifest.sealed`, `access.signed`, or anything under `access-held/`, `roots/`, `peers/`, `issuers/`, `leases/`, `refs/`, `grants/`, `commits/`, `quarantine/`, `snapshots/` or `packlets/`. These names are the constant `SPACE_LAYOUT_NAMES`.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Authority of stored records (Add)

Add directly after item 5 under **Reading**:

> When a `SpaceGrant` carries `issuer_cert` (`DelegatedIssuer`), rules 3 and 5 apply to both the `SpaceGrant` and its `DelegatedIssuer` certificate (including `issuer_cert.allowed_workspaces`, `allowed_roles`, `max_grant_ttl_hours`, and `revoked_at` for `issuer_cert.issuer_endpoint`), as specified in [`12-delegated-grants.md`](12-delegated-grants.md#verification-chain-and-revocation-cascade). Informational copies under `issuers/<issuer_mac>.sealed` are root-signed (`record_tag = "delegated-issuer"`) and read only by `kleya space issuer list`; they are never consulted for grant admission, `gc`, or `recover`.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → Access record and key generations (Add)

Add directly after **Who is revoked.**:

> A revocation entry naming `<endpoint_mac>` (or `member = null` for everybody) also ends every delegated `SpaceGrant` whose `issuer_cert.issuer_endpoint` matches that `<endpoint_mac>` when `issuer_cert.revocations` does not list the entry's `key_id`. The earliest applicable `revoked_at` across `grant` and `issuer_cert` ends the grant; see [`12-delegated-grants.md`](12-delegated-grants.md#verification-chain-and-revocation-cascade).

### `.specs/spaces/specs/04-mesh-and-credentials.md` → What a grant for a Node allows (Add)

> A coordinator host holding a root-signed [`DelegatedIssuer`](12-delegated-grants.md) may enroll ephemeral worker Nodes for workspaces matching `allowed_workspaces` without holding the Space root key. Delegated grants never authorize `--shared-write` and end immediately if the issuer is revoked.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`) (Modify)

Current text:

>    - Listener verifies `SpaceGrant_a` (`ML-DSA-65` and `Ed25519` must both pass against `SpaceId`, `SpaceGrant_a.member` matches `peer` from `kleyad`'s `SessionOpened`, and `now < SpaceGrant_a.expires_at`), encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b)`, which the dialer verifies under the same rules.

Becomes:

>    - Listener verifies `SpaceGrant_a` (`ML-DSA-65` and `Ed25519` must both pass directly against `SpaceId`, or via a root-signed `SpaceGrant_a.issuer_cert` per [`12-delegated-grants.md`](12-delegated-grants.md#verification-chain-and-revocation-cascade), `SpaceGrant_a.member` matches `peer` from `kleyad`'s `SessionOpened`, and `now < SpaceGrant_a.expires_at`), encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b)`, which the dialer verifies under the same rules.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space members <name> [--json]
> kleya space revoke <name> (--node <handle> | --member <endpoint_id>) [--allow-undelivered] [--yes]
> ```

Becomes:

> ```text
> kleya space members <name> [--json]
> kleya space issuer grant <name> (--node <handle> | --member <endpoint_id> --public-key <json-or-file> --output) --ws-pattern <pattern>... [--role writer|reader]... [--max-grant-ttl-hours <h>] [--ttl-days <d>]
> kleya space issuer list <name> [--json]
> kleya space issuer revoke <name> (--node <handle> | --member <endpoint_id>) [--allow-undelivered] [--yes]
> kleya space revoke <name> (--node <handle> | --member <endpoint_id>) [--allow-undelivered] [--yes]
> ```

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

> **`issuer grant`, `issuer list`, and `issuer revoke`** manage [`DelegatedIssuer`](12-delegated-grants.md) certificates using the Space's root key. `issuer grant --node <handle>` queries `EnrollInfo` from the coordinator's `kleya-spaced` over `CoreFrame::CapabilityControl`, prompts on stderr naming the coordinator endpoint, allowed workspace patterns, and TTL, signs `DelegatedIssuer`, stores an informational copy at `issuers/<issuer_mac>.sealed` via `kleya-spaced worker` (`issuer-put`), and delivers the certificate via `SpaceIpcRequest::InstallDelegatedIssuer` over `CoreFrame::CapabilityControl`. For offline provisioning, `--member <endpoint_id> --public-key <json-or-file> --output` writes the signed `DelegatedIssuer` JSON to stdout after storing the informational S3 copy. `issuer list [--json]` reads verified `issuers/*.sealed` records via `kleya-spaced worker` (`issuer-list` -> `issuers`) and emits `CliEnvelope` (`JsonList`) of `DelegatedIssuerInfo` items when `--json` is set. `issuer revoke` runs the same revocation and key-rotation flow as `kleya space revoke` (ending both the coordinator and every worker grant it minted) and deletes `issuers/<issuer_mac>.sealed` via `kleya-spaced worker` (`issuer-delete`).

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Add)

> - **Delegated issuer worker and IPC handlers:** `kleya-spaced worker` handles `issuer-put`, `issuer-list`, and `issuer-delete` for the informational `issuers/<issuer_mac>.sealed` index without exposing the root key to the worker. Mounted or headless `kleya-spaced` handles `SpaceIpcRequest::InstallDelegatedIssuer` forwarded over `CoreFrame::CapabilityControl` to store a verified root-signed `DelegatedIssuer` for the local coordinator endpoint.

### `.specs/spaces/README.md` → table (Add)

> | [`specs/12-delegated-grants.md`](specs/12-delegated-grants.md) | Delegated worker grants (`DelegatedIssuer`) for unattended scheduled and event-driven Nodes |

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

Becomes:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|issuer|revoke|rotate-keys|daemon> ...
> ```

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

> - `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

Becomes:

> - `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|issuer|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

### `.specs/02-cli-surface.md` → Output conventions (Add)

> `kleya space issuer list --json` emits `CliEnvelope` list items (`DelegatedIssuerInfo`). `kleya space issuer grant` and `kleya space issuer revoke` prompt for confirmation on stderr (default negative; `issuer revoke --yes` skips the prompt).

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

Becomes:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|issuer\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted) |

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify `DelegatedIssuer` grant chains across `space-core` and loopback `space-daemon`: a delegated grant for a matching workspace pattern passes on attach, flush, peer handshake, `gc`, and `recover`; a delegated grant with empty `workspaces` (`--shared-write`), a workspace outside `allowed_workspaces`, a TTL above `max_grant_ttl_hours`, an expiry past `issuer_cert.expires_at`, or a depth-2 issuer is rejected; `kleya space issuer grant` delivers via `InstallDelegatedIssuer` over `CoreFrame::CapabilityControl` and writes `issuers/<issuer_mac>.sealed` (recognized by `SPACE_LAYOUT_NAMES` on `init-check`), `issuer list` reports `active`, `expired`, and `revoked` entries including idle coordinators, and `issuer revoke` deletes `issuers/<issuer_mac>.sealed` and immediately rejects new records and peer handshakes from every worker Node holding a grant signed by that issuer while keeping records stored at or before `revoked_at` valid (even if `issuers/<issuer_mac>.sealed` is left behind or removed out-of-band).

---

## Type changes

```json
{
  "$comment": "Folds into .specs/spaces/specs/canonical-types.schema.json on merge. New: WorkspacePattern, DelegatedIssuer, DelegatedIssuerInfo, DelegatedIssuerIpcRequestVariants, DelegatedIssuerWorkerRequestVariants, DelegatedIssuerWorkerResponseVariants, InitStateVariant. Changed: SpaceGrant gains optional issuer_cert; SpaceIpcRequest gains install-delegated-issuer; WorkerRequest gains issuer-put/issuer-list/issuer-delete; WorkerResponse gains issuers and adds 'issuers/' to init-state.found.",
  "$defs": {
    "WorkspacePattern": {
      "type": "string",
      "description": "Exact WorkspaceName or prefix pattern ending in '-*' (e.g. 'agent-email-*').",
      "pattern": "^([a-z0-9][a-z0-9_-]{0,62}|[a-z0-9][a-z0-9_-]{0,60}-\\*)$",
      "maxLength": 63,
      "not": {
        "enum": ["repo", "artifacts", "shared"]
      }
    },
    "DelegatedIssuer": {
      "type": "object",
      "description": "Root-signed depth-1 delegation certificate, record tag delegated-issuer.",
      "additionalProperties": false,
      "required": [
        "version",
        "space_id",
        "issuer_endpoint",
        "issuer_public_key",
        "allowed_workspaces",
        "allowed_roles",
        "max_grant_ttl_hours",
        "issued_at",
        "expires_at",
        "key_id",
        "revocations",
        "signature"
      ],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "issuer_endpoint": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "issuer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "allowed_workspaces": {
          "type": "array",
          "minItems": 1,
          "maxItems": 32,
          "uniqueItems": true,
          "items": { "$ref": "#/$defs/WorkspacePattern" }
        },
        "allowed_roles": {
          "type": "array",
          "minItems": 1,
          "maxItems": 2,
          "uniqueItems": true,
          "items": { "enum": ["writer", "reader"] }
        },
        "max_grant_ttl_hours": { "type": "integer", "minimum": 1, "maximum": 24 },
        "issued_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "key_id": { "$ref": "#/$defs/KeyId" },
        "revocations": {
          "type": "array",
          "maxItems": 255,
          "uniqueItems": true,
          "items": { "$ref": "#/$defs/KeyId" }
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "SpaceGrant": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "member", "member_public_key", "role", "workspaces", "issued_at", "expires_at", "signature", "key_id", "revocations"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "member": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "member_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "role": { "enum": ["writer", "reader"] },
        "workspaces": {
          "type": "array",
          "items": { "$ref": "#/$defs/WorkspaceName" }
        },
        "site": {
          "$ref": "#/$defs/SiteLabel",
          "description": "Network location of member, for hydration rules only. Left out of the signed CBOR body when unset."
        },
        "issuer_cert": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/DelegatedIssuer" }],
          "description": "Present only when signed by a delegated coordinator; omitted from signed CBOR when null."
        },
        "issued_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "signature": { "$ref": "#/$defs/HybridSignature" },
        "key_id": { "$ref": "#/$defs/KeyId" },
        "revocations": {
          "description": "key_id of each MemberRevocation of member or of everybody in the access record that key_id names. Every other one ends the grant.",
          "type": "array",
          "maxItems": 255,
          "uniqueItems": true,
          "items": { "$ref": "#/$defs/KeyId" }
        }
      }
    },
    "DelegatedIssuerInfo": {
      "type": "object",
      "description": "One delegated issuer entry returned by kleya space issuer list --json.",
      "additionalProperties": false,
      "required": [
        "issuer_endpoint",
        "node",
        "allowed_workspaces",
        "allowed_roles",
        "max_grant_ttl_hours",
        "issued_at",
        "expires_at",
        "key_id",
        "status"
      ],
      "properties": {
        "issuer_endpoint": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "node": { "type": ["string", "null"], "minLength": 1 },
        "allowed_workspaces": {
          "type": "array",
          "minItems": 1,
          "maxItems": 32,
          "uniqueItems": true,
          "items": { "$ref": "#/$defs/WorkspacePattern" }
        },
        "allowed_roles": {
          "type": "array",
          "minItems": 1,
          "maxItems": 2,
          "uniqueItems": true,
          "items": { "enum": ["writer", "reader"] }
        },
        "max_grant_ttl_hours": { "type": "integer", "minimum": 1, "maximum": 24 },
        "issued_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "key_id": { "$ref": "#/$defs/KeyId" },
        "status": { "enum": ["active", "expired", "revoked"] }
      }
    },
    "DelegatedIssuerIpcRequestVariants": {
      "$comment": "Variants appended to SpaceIpcRequest.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "description": "Deliver a root-signed DelegatedIssuer certificate to the coordinator's kleya-spaced over CoreFrame::CapabilityControl.",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "config", "issuer_cert"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "install-delegated-issuer" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "issuer_cert": { "$ref": "#/$defs/DelegatedIssuer" }
          }
        }
      ]
    },
    "DelegatedIssuerWorkerRequestVariants": {
      "$comment": "Variants appended to WorkerRequest.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "description": "Store an informational root-signed DelegatedIssuer at issuers/<issuer_mac>.sealed.",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "issuer_cert"],
          "properties": {
            "kind": { "const": "issuer-put" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "issuer_cert": { "$ref": "#/$defs/DelegatedIssuer" }
          }
        },
        {
          "type": "object",
          "description": "List verified issuers/*.sealed records and judge each against access.signed.",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "branches", "copy"],
          "properties": {
            "kind": { "const": "issuer-list" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "branches": {
              "type": "array",
              "maxItems": 8,
              "items": { "$ref": "#/$defs/BranchKey" }
            },
            "copy": {
              "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceAccess" }]
            }
          }
        },
        {
          "type": "object",
          "description": "Delete the informational issuers/<issuer_mac>.sealed record after revoking an issuer.",
          "additionalProperties": false,
          "required": ["kind", "config", "subkeys", "issuer_endpoint"],
          "properties": {
            "kind": { "const": "issuer-delete" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "subkeys": { "$ref": "#/$defs/AttachSubkeys" },
            "issuer_endpoint": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
            }
          }
        }
      ]
    },
    "DelegatedIssuerWorkerResponseVariants": {
      "$comment": "Variants appended to WorkerResponse.oneOf on merge.",
      "oneOf": [
        {
          "type": "object",
          "description": "Reply to issuer-list.",
          "additionalProperties": false,
          "required": ["kind", "issuers", "issuers_total"],
          "properties": {
            "kind": { "const": "issuers" },
            "issuers": {
              "type": "array",
              "maxItems": 256,
              "items": { "$ref": "#/$defs/DelegatedIssuerInfo" }
            },
            "issuers_total": { "type": "integer", "minimum": 0 }
          }
        }
      ]
    },
    "InitStateVariant": {
      "$comment": "Replaces the init-state branch of WorkerResponse.oneOf on merge, adding 'issuers/' to found.",
      "type": "object",
      "description": "Reply to init-check, and to init if the stored manifest is not the one that was sent: occupied if another root key signed it, complete if it has other settings. found is a name of the layout that is in use, or null if state is empty.",
      "additionalProperties": false,
      "required": ["kind", "state", "found"],
      "properties": {
        "kind": { "const": "init-state" },
        "state": { "enum": ["empty", "complete", "unfinished", "keys-changed", "occupied"] },
        "found": {
          "enum": [
            null, "manifest.sealed", "access.signed", "access-held/", "roots/", "peers/", "issuers/",
            "leases/", "refs/", "grants/", "commits/", "quarantine/", "snapshots/", "packlets/"
          ]
        }
      }
    }
  }
}
```

---

## Implementation notes

1. Add `WorkspacePattern`, `DelegatedIssuer`, and optional `issuer_cert` on `SpaceGrant` in `crates/space-core/src/model/records.rs:467` (with `#[serde(default, skip_serializing_if = "Option::is_none")]` so root-signed grants stay wire-compatible).
2. Extend `verify_space_grant` in `crates/space-core/src/crypto/records.rs` and `RecordAuthority` in `crates/space-core/src/authority.rs` to check both `grant` and `issuer_cert` signatures, workspace pattern bounds, TTL bounds, and `SpaceAccess.revocations`.
3. Add `kleya space issuer grant|list|revoke` in `crates/kleya-cli/src/space/issuer.rs` and coordinator-side `AttachGrant` minting in `crates/kleya-cli/src/space/attach.rs` (when a host has a `DelegatedIssuer` key rather than a root `KeyEnvelope`).

---

## Merge plan

1. Create `.specs/spaces/specs/12-delegated-grants.md` from the new-page block above and add it to `.specs/spaces/README.md` and `AGENTS.md`.
2. Apply each `Modify` and `Add` block under `Proposed changes` to its canonical page and update each page's `**Date:**`.
3. Fold `Type changes` into `.specs/spaces/specs/canonical-types.schema.json` (appending `DelegatedIssuerIpcRequestVariants` to `SpaceIpcRequest.oneOf`, `DelegatedIssuerWorkerRequestVariants` to `WorkerRequest.oneOf`, `DelegatedIssuerWorkerResponseVariants` to `WorkerResponse.oneOf`, and replacing the `init-state` branch of `WorkerResponse.oneOf` with `InitStateVariant`).
4. Note: if merged after `2026-12-27-native_space_workflows.md`, merge the `kleya space` command-list additions cleanly without dropping `checkpoint|history|rollback|proposal|conflict`.
5. Set `**Status:**` in this file to `Merged`, add `**Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, add one `../` to each relative link, and move its entry in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- Delegated grants work identically for Native Spaces and Code Spaces because `SpaceGrant` verification is VCS-agnostic.

**Decisions**

- *Separate change spec from Native Spaces storage.* **Keep `DelegatedIssuer` independent of `VcsMode::Native`.** Unattended scheduled/CI Nodes in Code Spaces also benefit from workspace-scoped delegated grants without waiting on `crates/space-jj`.

**Open questions**

- *Coordinator audit log.* Should `kleya space members` display a `delegated_by` column showing `issuer_cert.issuer_endpoint` alongside each active worker member?
