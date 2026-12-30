# 01 — Domain Model

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya-core::model` holds shared workspace domain identifiers and primitives. Constructors validate identifiers at parse time. Component-specific domain models live in [`core/specs/01-identity-and-enrollment.md`](core/specs/01-identity-and-enrollment.md), [`nodes/specs/00-overview.md`](nodes/specs/00-overview.md), and [`spaces/specs/01-domain-model.md`](spaces/specs/01-domain-model.md).

See [`canonical-types.schema.json`](canonical-types.schema.json) for the JSON Schema mirror of shared root entities.

---

## Validation discipline

- String identifiers expose validated constructors.
- Identifier regexes compile lazily. Tag constructors measure UTF-8 bytes. See [development guidelines](development-guidelines.md) for boundary-test policy.

---

## Identifiers and names

| Newtype | Regex | Max bytes | Source |
|---|---|---|---|
| `InstanceName` | `^[a-z0-9][a-z0-9-]{0,62}$` | `INSTANCE_NAME_BYTES_MAX = 63` | [model/instance.rs](../crates/kleya-core/src/model/instance.rs) |
| `InstanceId` | `^i-[0-9a-f]{8,32}$` | n/a | [model/instance.rs](../crates/kleya-core/src/model/instance.rs) |
| `Region` | `^[a-z]{2}-[a-z]+-[0-9]+$` | n/a | [model/region.rs](../crates/kleya-core/src/model/region.rs) |
| `AmiId` | `^ami-[0-9a-f]{8,17}$` | n/a | [model/region.rs](../crates/kleya-core/src/model/region.rs) |
| `SubnetId` | `^subnet-[0-9a-f]{8,17}$` | n/a | [model/region.rs](../crates/kleya-core/src/model/region.rs) |
| `SecurityGroupId` | `^sg-[0-9a-f]{8,17}$` | n/a | [model/region.rs](../crates/kleya-core/src/model/region.rs) |
| `Blake3Digest` | `^[0-9a-f]{64}$` | 64 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `IrohEndpointId` | `^[0-9a-f]{64}$` | 64 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `CapabilityName` | `^[a-z][a-z0-9-]{0,31}$` | 32 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `PluginName` | `^[a-z][a-z0-9-]{0,31}$` | 32 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `SecretName` | `^[a-z][a-z0-9-]{0,31}$` | 32 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `LibraryName` | `^[a-z][a-z0-9-]{0,31}$`, not `kleya-library` | 32 | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `SecretVariable` | See [Stored secrets](11-credentials-and-sso.md#stored-secrets) | `SECRET_VARIABLE_BYTES_MAX = 128` | [secrets.rs](../crates/kleya-core/src/secrets.rs) |
| `AlpnName` | `^kleya/(core\|node\|space\|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$` | `ALPN_BYTES_MAX = 64` | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| `IpcVersion` | integer `>= 1` | `u32` | [model/primitives.rs](../crates/kleya-core/src/model/primitives.rs) |
| Tag key | non-empty | `TAG_KEY_BYTES_MAX = 128` | [model/tag.rs](../crates/kleya-core/src/model/tag.rs) |
| Tag value | (no minimum) | `TAG_VALUE_BYTES_MAX = 256` | [model/tag.rs](../crates/kleya-core/src/model/tag.rs) |

---

## Entities

### `Tag` ([model/tag.rs](../crates/kleya-core/src/model/tag.rs))

A `(String, String)` pair with length validation. Management tag keys identify Kleya-owned cloud Nodes:

- `KLEYA_TAG_NAME = "Name"` — human handle
- `KLEYA_TAG_MANAGED = "kleya:managed"` — value `"true"` for instances Kleya owns
- `KLEYA_TAG_TRANSPORT = "kleya:transport"` — value `"iroh"` for Kleya Nodes

**Tag-match semantics.** When filtering by `kleya:managed`, the match is on **key AND value** (`tag:kleya:managed=true`). A tag with key `kleya:managed` and any value other than `"true"` is not a managed Node.

### Node entities

`ProviderNode`, `NodeLaunchSpec`, `NodeProviderInfo`, `RemoteMachine`, `RemoteJob`, `RemoteArgv`, and `TerminalAdapter` belong to [`nodes`](nodes/README.md). Shared instance mapping and market helpers (`Instance`, `InstanceState`, `InstanceFilter`, `MarketKind`, `SpotType`) and validated resource ID newtypes (`AmiId`, `SubnetId`, `SecurityGroupId`) remain in `kleya-core::model` for consumption by `kleya-node-aws` and shared error variants. Host identity and pairing trust live in `HostBinding` (owned by [`core`](core/README.md)). Legacy SSH `KeyPair`, `TemplateSpec`, and `LaunchRequest` entities are removed in the Nodes clean break.

### Space entities

Space identifiers (`SpaceName`, `WorkspaceName`, `SpaceId`), cryptographic grants (`SpaceGrant`, `KeyEnvelope`, `CommitSigningCert`, `CommitAttestation`), Merkle snapshots, and workspace leases live in [`spaces/specs/01-domain-model.md`](spaces/specs/01-domain-model.md).

---

## Relationships

Provider lookup through the selected `kleya-node-<provider>` plugin (`node-provider/v1`) remains authoritative for cloud Node selection. A private local `HostBinding` indexed by provider, scope, and immutable host ID (see [`core/specs/01-identity-and-enrollment.md`](core/specs/01-identity-and-enrollment.md)) supplies post-quantum trust state only. On one host, a name belongs to at most one `HostBinding` and never moves to another while that exists (see [Names of Nodes](06-launch-and-connect.md#names-of-nodes)). Bare-metal, macOS, and container Nodes enroll directly into `HostBinding` via `--fingerprint` without a cloud compute provider plugin.

---

## Lifecycle: cloud Node

Mapped by each compute provider plugin (`ProviderNodeState` in [`nodes/specs/canonical-types.schema.json`](nodes/specs/canonical-types.schema.json)):

```text
   pending ── Launch ──▶ running ── Terminate ──▶ terminating ──▶ terminated
                            │
                            ├── stopping ──▶ stopped
                            │
                            └── unknown
```

`wait-running` polls the provider until `ProviderNodeState == "running"` within the wait budget (default 600 s). SIGINT sends a `cancel` RPC to the plugin before teardown and returns `Error::NodeWaitCancelled` / `Error::Cancelled` (exit 130).

---

## Schema boundaries

[Canonical definitions](canonical-types.schema.json) describe shared primitives, provider-neutral `Config`, `SessionSources` / `SessionIdentity` / `SessionGrant` / `SessionPacket`, `RemoteMachine` / `RemoteJob` / `RemoteArgv` / `TerminalAdapter`, `ExitCode`, and `Error`. Package-specific schemas live in [`core/specs/canonical-types.schema.json`](core/specs/canonical-types.schema.json), [`cli/specs/canonical-types.schema.json`](cli/specs/canonical-types.schema.json), [`nodes/specs/canonical-types.schema.json`](nodes/specs/canonical-types.schema.json), and [`spaces/specs/canonical-types.schema.json`](spaces/specs/canonical-types.schema.json).

## Required query patterns

Cloud compute queries (`list`, `describe`, `find-by-nonce`, `terminate`, `wait-running`, `enrollment-preflight`, `enrollment-seal`) dispatch to the active `kleya-node-<provider>` plugin over `node-provider/v1`, documented in [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md).

| Query | Access path | Where used |
|---|---|---|
| List managed cloud Nodes | `node-provider/v1` `list` (`name` filter optional) | `list`, `connect`, `terminate`, `node` |
| Describe one cloud Node by ID | `node-provider/v1` `describe` | `connect`, `node`, `terminate` |
| Recover interrupted launch | `node-provider/v1` `find-by-nonce` | Launch recovery |
| Terminate cloud Node | `node-provider/v1` `terminate` | `terminate` |

The handle-resolution outcomes (`InstanceNotFound`, single hit, `AmbiguousHandle` / `AmbiguousNodeHandle`) are spelled out in [06-launch-and-connect.md](06-launch-and-connect.md).

---

## Assumptions and open questions

**Assumptions**

- Compute provider plugins validate provider-native resource identifiers at their plugin boundary and expose provider-neutral `ProviderNodeId` strings (`1..=128` chars) to `kleya`.

**Decisions**

- *Newtypes wrap `String`, not `Vec<u8>` or `[u8; N]`.* **Simpler ownership; UTF-8 boundary at the constructor.** Every public path through `kleya-core` requires UTF-8 (config files, JSON-RPC frames, IPC frames), so a `String` newtype is the smallest representation that carries the invariant.
- *Retire legacy SSH/template entities.* **Remove `KeyPair`, `TemplateSpec`, and `LaunchRequest` from the canonical model.** Keeps `kleya-core` focused on modular Core, Nodes, and Spaces primitives.

**Open questions**

- (None at this stage.)
