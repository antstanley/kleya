# 01 — Domain Model

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya-core::model` holds the workspace's domain types. Constructors validate identifiers. Some fields, including DNS and instance type, remain strings.

See [`canonical-types.schema.json`](canonical-types.schema.json) for the JSON Schema mirror of every entity below.

---

## Validation discipline

- String identifiers expose validated constructors. TemplateVersion wraps a u64.
Identifier regexes compile lazily. Tag constructors measure UTF-8 bytes. See [development guidelines](development-guidelines.md) for boundary-test policy.

---

## Identifiers and names

| Newtype | Regex | Max bytes | Source |
|---|---|---|---|
| `InstanceName` | `^[a-z0-9][a-z0-9-]{0,62}$` | `INSTANCE_NAME_BYTES_MAX = 63` | [model/instance.rs](../crates/kleya-core/src/model/instance.rs) |
| `InstanceId` | `^i-[0-9a-f]{8,32}$` | n/a | [model/instance.rs](../crates/kleya-core/src/model/instance.rs) |
| `KeyName` | `^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,127}$` | `KEY_NAME_BYTES_MAX = 128` | [model/key.rs](../crates/kleya-core/src/model/key.rs) |
| `Region` | `^[a-z]{2}-[a-z]+-[0-9]+$` | n/a | [model/region.rs](../crates/kleya-core/src/model/region.rs) |
| Tag key | non-empty | `TAG_KEY_BYTES_MAX = 128` | [model/tag.rs](../crates/kleya-core/src/model/tag.rs) |
| Tag value | (no minimum) | `TAG_VALUE_BYTES_MAX = 256` | [model/tag.rs](../crates/kleya-core/src/model/tag.rs) |

`KeyName`'s leading-character class excludes `.` so `KeyName + ".pem"` cannot resolve to a hidden file or a path-traversal segment. The trailing class allows `.` for versions like `kleya.v2`. The intersection of EC2 key-pair naming rules and POSIX-portable filename characters drives the regex; reject anything else at the boundary so `<KeyName>.pem` is always safe to write.

---

## Entities

### `Instance` ([model/instance.rs](../crates/kleya-core/src/model/instance.rs))

The [AWS mapper](../crates/kleya-aws/src/mapping.rs) converts an EC2 record without requiring a management tag. A missing or invalid ID produces no record. Listing skips such records.

- `id: InstanceId`
- `name: Option<InstanceName>` (from the `Name` tag)
- `state: InstanceState` — `Pending | Running | ShuttingDown | Terminated | Stopping | Stopped | Other(String)`
- `public_dns: Option<String>`, `public_ip: Option<String>`
- `tags: Vec<Tag>` contains only complete, valid pairs. Invalid tags are dropped. A missing or invalid Name leaves name absent. Empty DNS becomes absent. A missing state maps to Other("unknown").

InstanceFilter carries name, managed_only and states. EC2 applies the name and ownership predicates. Both adapters use InstanceFilter::matches_state on the mapped state. An empty shortlist accepts every state. Listing retains its existing tag filtering. Attachment and service operations validate transport evidence on the selected raw provider record before discarding invalid tags.

### `KeyName` / `KeyPair` / `PublicKey` / `Fingerprint` ([model/key.rs](../crates/kleya-core/src/model/key.rs))

- `KeyName` — validated newtype (see regex above).
- `PublicKey(String)` — OpenSSH wire-format text of the public half (`ssh-ed25519 AAAA…`).
- `KeyPair { name: KeyName, public: PublicKey, private: String }` — only returned by `KeyStore::generate`; the `private` field is the OpenSSH-PEM body that was newly written to disk at mode `0o600`.
- `Fingerprint(String)` — EC2-style **MD5 of the DER-encoded SubjectPublicKeyInfo** of the public key, formatted as colon-separated lowercase hex (`aa:bb:cc:…`, 47 chars). The local `KeyStore::fingerprint` impl computes this from the stored public half so it compares equal to what AWS returns from `DescribeKeyPairs` for an `ImportKeyPair`-imported key.

### `TemplateSpec` and friends ([model/template.rs](../crates/kleya-core/src/model/template.rs))

A launch-template description, used both for `ensure_default_template` and for explicit `template create / update`:

- `name: TemplateName(String)` (the human handle)
- `ami_id: Option<AmiId>` and `ami_alias: Option<String>` — automatic creation sets the resolved ID. Explicit construction can leave both absent. The EC2 builder reads only the ID
- `instance_type: String` — passed verbatim to AWS (e.g., `m8g.xlarge`)
- `key_name: KeyName`
- `security_group_ids: Vec<SecurityGroupId>` — empty means "let AWS apply the VPC default SG"; the adapter omits the field rather than passing `Some(vec![])`
- `subnet_id: Option<SubnetId>` — retained in core but omitted from the EC2 request
- `market: MarketKind { Spot | OnDemand }`, `spot_type: SpotType { OneTime | Persistent }`
- `tags: Vec<Tag>` — `Project=kleya` is always prepended; the four management tags are added at `instance_launch` time, not on the template
- `user_data_base64: String` — output of [`bootstrap::encode`](../crates/kleya-core/src/bootstrap/encode.rs); see [05-bootstrap-rendering.md](05-bootstrap-rendering.md) for the encoding pipeline

`TemplateId(String)` and `TemplateVersion(u64)` are opaque AWS handles; `TemplateSummary` bundles `(id, name, latest_version)`.

### `LaunchRequest` ([model/launch.rs](../crates/kleya-core/src/model/launch.rs))

The runtime invocation shape, distinct from `TemplateSpec` which describes the durable template:

- `template: TemplateName`
- `instance_name: InstanceName` — printed at launch and used as the `Name` tag
- `instance_type_override`, `market_override`, `spot_type_override` — the adapter applies a supplied instance type and explicit spot options. On-demand omits the market override.
- `extra_tags: Vec<Tag>` — the AWS launch builder ignores this field
- `key_name: KeyName` — the adapter uses it for both the launch key override and the `kleya:key` tag

`Deadline { timeout, poll_interval, cancel: Option<CancellationToken> }` is threaded through `instance_wait_running` so the loop observes SIGINT without waiting for the next poll. See [06-launch-and-connect.md](06-launch-and-connect.md).

### `Tag` ([model/tag.rs](../crates/kleya-core/src/model/tag.rs))

A `(String, String)` pair with length validation. Management tag keys span both launch modes:

- `KLEYA_TAG_NAME = "Name"` — human handle
- `KLEYA_TAG_MANAGED = "kleya:managed"` — value `"true"` for instances kleya owns
- `KLEYA_TAG_TRANSPORT = "kleya:transport"` — value `"iroh"` for service launches
- `KLEYA_TAG_TEMPLATE = "kleya:template"` — template name an SSH instance was launched from
- `KLEYA_TAG_KEY = "kleya:key"` — `KeyName` of the private key that opens an SSH instance

Service launches use Name and kleya:managed=true plus `KLEYA_TAG_TRANSPORT = "kleya:transport"` with value `iroh`. The four existing keys (`Name`, `kleya:managed`, `kleya:template`, `kleya:key`) describe SSH launches. ManagementTagKey covers both sets.

**Tag-match semantics.** When filtering by `kleya:managed`, the match is on **key AND value** (`tag:kleya:managed=true`). A tag with key `kleya:managed` and any value other than `"true"` is not a managed instance.

### Service entities

`ServiceLaunch` is the resolved input for a direct, keyless launch. `RemoteMachine` holds persistent settings, `RemoteJob` holds one execution request and `RemoteArgv` carries a literal program and arguments. `TerminalAdapter` describes how to create an optional external session. `RemoteBinding` records the authenticated relationship between one controller and one box. See [12-remote-service.md](12-remote-service.md).

---

## Relationships

SSH launch relationships:

```
TemplateSpec ─┐
              ├── (referenced by name) ── LaunchRequest ── (creates) ── Instance
KeyName ──────┘                                                          │
                                                                         ├── tags
                                                                         │     ├── Name
                                                                         │     ├── kleya:managed=true
                                                                         │     ├── kleya:template=<TemplateName>
                                                                         │     └── kleya:key=<KeyName>
                                                                         │
KeyStore (fs) ──── fingerprint ─── must equal ─── CloudCompute::keypair_fingerprint
                                                  (EC2 DescribeKeyPairs)
```

The existing keypair relationships and key queries apply to SSH launches only. On an identified SSH box, connect selects the private key named by `kleya:key`; an invalid value fails validation, and only an absent tag allows fallback to the configured default on identified managed SSH instances. Service boxes have no `kleya:key`. Provider lookup remains authoritative for instance selection. A private local `RemoteBinding` indexed by provider, account, region and immutable instance ID supplies trust state only. Never reuse it by name or fall back to an SSH key for service boxes.

---

## Lifecycle: keypair

Only non-dry SSH launches observe local and provider SSH keys. LaunchService asks for the provider fingerprint, and registration can require additional lookups before and after import. Dry-run stops before key reconciliation. Service identity files have an independent lifecycle.

```
         ┌───────────────────────────────────────────────────────────┐
         │             (KeyStore::exists, EC2 fingerprint)           │
         └────────────┬───────────────┬───────────────┬──────────────┘
                      │               │               │
              (true, Some)      (true, None)     (false, Some)    (false, None)
                      │               │               │               │
   fingerprints match?      ImportKeyPair      Error::KeyOrphaned   generate Ed25519
        │       │             (re-register)                          → write 0600
       yes      no                                                   → ImportKeyPair
        │       │
        ▼       ▼
       OK   Error::KeyMismatch
```

With `--regenerate-key`, the orphan branch deletes the cloud key, generates a local pair and imports the new public key. This flag does not repair a mismatch.

Fingerprints compared are the EC2-style MD5-of-DER-SPKI value (47 chars, colon-separated lowercase hex). The adapter trusts the cloud fingerprint string without normalizing it. It additionally issues a follow-up `DescribeKeyPairs` after `ImportKeyPair` to guard the narrow TOCTOU window where AWS reports `InvalidKeyPair.Duplicate` for a key that was deleted between cache invalidation and the call.

## Lifecycle: instance

Mapped at the adapter boundary from EC2 instance state names.

```
   Pending ── RunInstances ──▶ Running ── TerminateInstances ──▶ ShuttingDown ──▶ Terminated
                                  │
                                  ├── Stopping ──▶ Stopped (not currently used by kleya)
                                  │
                                  └── Other(String) (unrecognised raw EC2 state)
```

`instance_wait_running` polls `Describe*` on `poll_interval` (default 5 s) and returns a Running result before checking elapsed time. With any other state it fails at the timeout (default 600 s) or the attempt cap (whole timeout seconds divided by whole interval seconds, rounded down, plus two). A cancelled `CancellationToken` aborts the sleep immediately and returns `Error::Cancelled { instance }` rather than `Error::LaunchWaitTimeout`.

---

## Schema boundaries

[Canonical definitions](canonical-types.schema.json) describe validated values. ManagementTagKey names the management tag keys. InstanceFilter carries optional name, managed-only selection and states. LaunchPlan, ConnectPlan and SshCommand are documentation projections of the [in-process plans](06-launch-and-connect.md), with the key path shown as text. Deadline projects durations in whole seconds and omits the cancellation token. Tag limits count UTF-8 bytes in Rust and characters in JSON Schema.

## Required query patterns

| Query | Access path | Where used |
|---|---|---|
| Find managed instance by `Name` tag | `instance_list(InstanceFilter { name: Some(handle), managed_only: true, .. })` | `connect`, `terminate`, `remote` |
| Resolve an ID | `instance_describe` for connect and remote, `instance_terminate` for termination | Direct ID handles |
| Recover interrupted service launch | `instances_by_launch_nonce(nonce)` | Service launch journal recovery |
| Confirm a key pair exists | `keypair_fingerprint(KeyName) -> Option<Fingerprint>` | `ensure_keypair` (non-dry SSH launches) |
| Find a template by name | `template_get_by_name(TemplateName) -> Option<TemplateSummary>` | `build_plan` (SSH launches), `template update` |
| Lookup default VPC subnet | `resolve_default_subnet() -> SubnetId` | `ensure_template` (SSH) and service launches (lowest AZ, then lowest subnet ID) |
| Resolve AL2023 AMI by alias | `resolve_ami_alias(&str) -> AmiId` | `build_plan` (SSH) and service launches (`amazon-linux-2023-{arm64,x86_64}`) |

Only SSH launches require keypair and template lookups. Both modes resolve the image alias. Service launches also select a subnet directly. Remote commands use the managed name or ID lookup and require management even for explicit IDs.

The handle-resolution outcomes (`InstanceNotFound`, single hit, `AmbiguousHandle`) are spelled out in [06-launch-and-connect.md](06-launch-and-connect.md).

---

## Assumptions and open questions

**Assumptions**

- AWS resource IDs match their documented regexes (`i-…`, `sg-…`, `subnet-…`, `ami-…`). Adapter conversions use typed constructors.
- An instance's `kleya:key` tag value, if present, is itself a valid `KeyName` — written by `instance_launch` from a validated `KeyName`.
- Provider tags can exceed local byte caps even when they fit a character limit. Filtering and key selection operate on the tags retained by the mapper.

**Decisions**

- *Newtypes wrap `String`, not `Vec<u8>` or `[u8; N]`.* **Simpler ownership; UTF-8 boundary at the constructor.** Every public path through `kleya-core` already requires UTF-8 (config files, regexes, tag values), so a `String` newtype is the smallest representation that carries the invariant.
- *Single `KeyName` regex spans EC2 + filesystem constraints.* **The intersection is small enough that two regexes would diverge.** A future GCP / Hetzner adapter that has stricter naming will validate again at its boundary; `kleya-core` keeps one rule.
- *Fingerprint comparison.* **Used a normalized text representation.** Fingerprint::new checks 16 lowercase hex pairs. The trusted constructor skips that check.

**Open questions**

- Should the adapter apply extra_tags supplied in LaunchRequest?
