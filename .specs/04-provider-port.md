# 04 — Provider Port

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya-core` describes the cloud provider as an asynchronous compute port and a synchronous key port — `CloudCompute` for compute resources and `KeyStore` for local key material. The AWS implementation lives in `kleya-aws`; the in-memory fakes used by the command tests live behind a `test-support` feature in `kleya-core`. `kleya-core` never imports `aws-sdk-*` directly.

---

## Responsibilities

1. Define a provider-neutral surface for every external operation `kleya` performs: compute lifecycle, default-resource lifecycle, AMI resolution, key pair imports, subnet lookup.
2. Make idempotency a contract rather than a hint — `ensure_default_*` methods must succeed when called repeatedly with the same arguments.
3. Translate provider-specific errors into `kleya_core::Error::Adapter { provider, source }` at the public boundary so `kleya-core` never sees `aws_sdk_ec2::Error`.

---

## `CloudCompute` trait

[crates/kleya-core/src/ports/cloud_compute.rs](../crates/kleya-core/src/ports/cloud_compute.rs).

```rust
#[async_trait]
pub trait CloudCompute: Send + Sync {
    // Launch templates
    async fn template_create(&self, spec: &TemplateSpec) -> Result<TemplateId>;
    async fn template_update(&self, id: &TemplateId, spec: &TemplateSpec) -> Result<TemplateVersion>;
    async fn template_list(&self) -> Result<Vec<TemplateSummary>>;
    async fn template_delete(&self, id: &TemplateId) -> Result<()>;
    async fn template_get_by_name(&self, name: &TemplateName) -> Result<Option<TemplateSummary>>;

    async fn template_default_key(&self, id: &TemplateId) -> Result<Option<KeyName>>;

    // Instances
    async fn instance_launch(&self, req: &LaunchRequest) -> Result<Instance>;
    async fn instance_list(&self, filter: &InstanceFilter) -> Result<Vec<Instance>>;
    async fn instance_describe(&self, id: &InstanceId) -> Result<Instance>;
    async fn instance_terminate(&self, id: &InstanceId) -> Result<()>;
    async fn instance_wait_running(&self, id: &InstanceId, deadline: Deadline) -> Result<Instance>;

    // Default-resource lifecycle (idempotent)
    async fn ensure_default_security_group(&self, name: &str) -> Result<SecurityGroupId>;
    async fn ensure_default_keypair(&self, name: &KeyName, public_key: &PublicKey) -> Result<()>;
    async fn ensure_default_template(&self, spec: &TemplateSpec) -> Result<TemplateId>;

    // Resolution helpers
    fn fingerprint_algorithm(&self) -> &'static str;
    async fn keypair_delete(&self, name: &KeyName) -> Result<()>;
    async fn keypair_fingerprint(&self, name: &KeyName) -> Result<Option<Fingerprint>>;
    async fn resolve_default_subnet(&self) -> Result<SubnetId>;
    async fn resolve_ami_alias(&self, alias: &str) -> Result<AmiId>;
}
```

The port covers templates, instances, defaults and resolution. Key regeneration uses keypair_delete. The AWS fingerprint_algorithm label is `md5-spki-ed25519`.

### Idempotency contract

The adapter reuses resources by name. Sequential reuse and a race between two creators
have different outcomes. Core does not retry duplicate errors. The [EC2 adapter](../crates/kleya-aws/src/ec2.rs)
handles each operation separately.

- `ensure_default_security_group(name)` looks up the group and creates it if absent.
  On `InvalidGroup.Duplicate` it looks up the ID again. Both paths authorize TCP 22
  from `0.0.0.0/0` and accept `InvalidPermission.Duplicate`.
- `ensure_default_keypair(name, public_key)` returns immediately if the name exists.
  After import or `InvalidKeyPair.Duplicate`, it describes the key again and requires
  a result. This confirms presence only. [Launch](06-launch-and-connect.md#keypair-lifecycle)
  compares fingerprints when both halves exist at initial observation.
- `keypair_delete(name)` accepts `InvalidKeyPair.NotFound` and propagates other delete
  failures. It then calls `DescribeKeyPairs` once. A successful response still listing
  the key yields a postcondition failure mapped to `Adapter` (exit 70). The current
  adapter ignores errors from this follow-up read, so success alone cannot prove absence.
  The in-memory implementation removes the entry and tolerates an absent name.
- `ensure_default_template(spec)` returns the existing ID without comparing or updating
  its contents. Otherwise it creates the template. A competing create can still return
  an adapter error. Use `template update` to change an existing template.

### Tag-match semantics

`instance_list(InstanceFilter { managed_only: true, .. })` matches **key AND value** — `tag:kleya:managed=true`. A tag with key `kleya:managed` and any other value is not a managed instance. The AWS adapter translates this into a `tag:kleya:managed=true` describe-instances filter.

The EC2 implementation follows DescribeInstances continuation tokens and applies the managed and name filters in the request. After mapping it filters by the optional state shortlist. Template listing also consumes the SDK paginator. It skips records with missing or invalid names or IDs and negative latest versions. A missing latest version becomes zero.

### Deterministic resolution

Within the default VPC response, the adapter selects the lowest (availability zone, subnet ID) pair in lexical order. It skips records missing either field.

`resolve_ami_alias(alias)` translates a stable shorthand to an SSM-public-parameter lookup and returns the resolved AMI id at launch time. Today two aliases are supported:

| Alias | SSM parameter |
|---|---|
| `amazon-linux-2023-arm64` | `/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64` |
| `amazon-linux-2023-x86_64` | `/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-x86_64` |

Any other alias returns `Error::UnknownAmiAlias`.

---

## `KeyStore` trait

[crates/kleya-core/src/ports/key_store.rs](../crates/kleya-core/src/ports/key_store.rs).

```rust
pub trait KeyStore: Send + Sync {
    fn ensure_dir(&self) -> Result<PathBuf>;
    fn generate(&self, name: &KeyName) -> Result<KeyPair>;
    fn read_public(&self, name: &KeyName) -> Result<PublicKey>;
    fn private_path(&self, name: &KeyName) -> Result<PathBuf>;
    fn exists(&self, name: &KeyName) -> bool;
    fn delete(&self, name: &KeyName) -> Result<()>;

    /// EC2-style MD5 of the DER-encoded SPKI of the public key, colon-separated
    /// lowercase hex. Must equal what AWS returns from `DescribeKeyPairs`.
    fn fingerprint(&self, name: &KeyName) -> Result<Fingerprint>;
}
```

The production implementation is `FsKeyStore` in [crates/kleya-cli/src/key_store_fs.rs](../crates/kleya-cli/src/key_store_fs.rs):

- Directory permissions: `0o700`, set and checked by `ensure_dir` for `keys.dir`.
- File permissions: `0o600`, asserted on read and after write.
- Key algorithm: **Ed25519** via the `ssh-key` crate; private half written in OpenSSH format.
- Fingerprint: MD5 over the manually-constructed DER SPKI bytes for Ed25519 (`30 2A 30 05 06 03 2B 65 70 03 21 00 || <32-byte pubkey>` → MD5 → colon-separated hex). The SPKI construction is a single 44-byte buffer with `assert_eq!(der.len(), 44)`; the output is `assert_eq!(out.len(), 47)`.

**Important.** It is *not* correct to MD5 the OpenSSH wire-format body (the bytes between `ssh-ed25519 ` and the comment) — those bytes differ from the DER SPKI and would not match `DescribeKeyPairs`. The handcrafted DER prefix is the load-bearing detail here.

---

## Supporting ports

### `Clock` ([ports/clock.rs](../crates/kleya-core/src/ports/clock.rs))

```rust
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, dur: Duration);
}
```

SystemClock uses Instant and thread sleep. Async readiness polling uses Tokio and wait_or_cancel.

### `IdGen` ([ports/id_gen.rs](../crates/kleya-core/src/ports/id_gen.rs))

```rust
pub trait IdGen: Send + Sync {
    fn name(&self) -> String;
}
```

Production impl is `AdjAnimalIdGen` — two static word lists indexed by `SystemTime::now().duration_since(UNIX_EPOCH).as_nanos()` (and `nanos / 7` for the noun). Produces names like `kleya-brave-otter`, satisfying the `InstanceName` regex by construction. Tests use `FakeIdGen` with a fixed sequence.

---

## AWS adapter — `AwsEc2`

[crates/kleya-aws/src/ec2.rs](../crates/kleya-aws/src/ec2.rs). Implements `CloudCompute` against `aws-sdk-ec2` plus `aws-sdk-ssm` (for the AMI alias resolver). The adapter has three integration points.

1. **Client-injection.** The `AwsEc2` struct holds `Arc<Ec2Client>` and `Arc<SsmClient>` so test code in `kleya-aws` can build them against a Floci emulator endpoint via `client::build_ec2_client(region, endpoint_url)`. The [Floci harness](../crates/kleya-aws/tests/floci/mod.rs) supplies its endpoint to that wrapper. CI supplies test credentials. Production [dispatch](../crates/kleya-cli/src/dispatch.rs) calls `client::load_config(region, None, profile)` once to construct both clients. `kleya-core` never sees this knob.
2. **Builder mapping is centralised in `build_request_launch_template_data`.** This is the one place `TemplateSpec` becomes a `RequestLaunchTemplateData`. Per-field rules: empty `security_group_ids` is omitted entirely (rather than `Some(vec![])`) so AWS applies the VPC default SG; `MarketKind::OnDemand` omits the market-options field; `ami_id` supplies the image when present. Neither `ami_alias` nor `subnet_id` is mapped. Automatic creation still performs both lookups. Only the AMI result determines a request field. RunInstances does not supply a subnet override either.
3. **Error surface.** `AwsError::Sdk` wraps a `BoxError`, `AwsError::MissingField` wraps a static `&'static str`, `AwsError::SsmMissing` wraps an SSM parameter name. `PostconditionViolated` carries the operation and detail. The `From<AwsError> for kleya_core::Error` impl calls `Error::adapter("aws-ec2", e)`, so the public error always carries the provider tag.

### Template versions

The adapter creates a version and then calls ModifyLaunchTemplate to make it the default.
A failed second request leaves the new version in place. TemplateSummary reports latest_version.
RunInstances references the template by name without an explicit version, so it uses the default.
For an existing template, template_default_key reads the $Default version by ID using DescribeLaunchTemplateVersions. Missing version data fails the lookup. A version without a key returns None.
The launch request explicitly passes the reconciled key and tags the instance with that same name. A template update between planning and submission cannot change this key selection.

### Cancellation in poll loops

`instance_wait_running` and the CLI's `ssh_probe::probe_ssh_ready` use a shared helper `kleya_core::util::wait_or_cancel(interval, cancel)` that does:

```rust
match &cancel {
    Some(c) => tokio::select! {
        () = c.cancelled() => return true,
        () = tokio::time::sleep(interval) => return false,
    },
    None => { tokio::time::sleep(interval).await; false }
}
```

Callers observe a `true` return as cancellation and short-circuit with `Error::Cancelled { instance }`. There is no separate top-of-loop `is_cancelled()` check — `wait_or_cancel` is the single point that sees the token.

### `RunInstances` tagging

Every instance launched by the AWS adapter is tagged with at minimum:

```
Name             = <instance_name>
kleya:managed    = "true"
kleya:template   = <template_name>
kleya:key        = <key_name>
```

The template supplies Project and configured tags. The instance request supplies the four tags above and ignores LaunchRequest.extra_tags. Connect reads kleya:key for private key selection.

---

## In-memory fakes (`test_support`)

Feature-gated under `test-support` in `kleya-core` ([test_support/mod.rs](../crates/kleya-core/src/test_support/mod.rs)):

- `InMemoryCompute` holds one Mutex around shared state containing separate maps for templates, instances, groups and key fingerprints.
- `InMemoryKeyStore` — analogous for `KeyStore`. Bypasses Unix mode-bit assertions.
- `FakeClock`, `FakeIdGen` — deterministic time and name generation.

The CLI dev dependency enables test-support during workspace tests. The isolated core command integration target requires explicit feature selection.

---

## Assumptions and open questions

**Assumptions**

- AWS SDK error metadata exposes `code()` on every error variant we filter on (`InvalidGroup.Duplicate`, `InvalidKeyPair.Duplicate`, `InvalidPermission.Duplicate`). The `aws-sdk-ec2` impl currently satisfies this through `ProvideErrorMetadata`.
- SSM `GetParameter` for the documented AL2023 public parameters does not require elevated IAM beyond the `ssm:GetParameter` action on the `aws:*` namespace.
- Floci behaves like real EC2 for the operations the integration tests exercise. The one known divergence (`CreateLaunchTemplate` unsupported by Floci today) is documented in [CONTRIBUTING.md](../CONTRIBUTING.md) and surfaced as `continue-on-error: true` in CI.

**Decisions**

- *Template identity.* **Reused the provider name.** Automatic launch leaves an existing same-name template unchanged.
- *Confirm-after-import on key pairs.* **Unconditional follow-up `DescribeKeyPairs` after a successful or duplicate `ImportKeyPair`.** Cheap (~50 ms) insurance against a real TOCTOU we hit during development; not worth dropping.
- *Subnet ties.* **Selected the lowest ID within the first zone.** Provider response ordering no longer breaks a tie.
- *Empty `security_group_ids` omits the field.* **`Some(vec![])` would tell EC2 "explicitly no SGs", which is an error.** Treat empty as "use the VPC default" and let AWS apply it.
- *MD5-of-DER-SPKI fingerprint, not OpenSSH wire-format.* **EC2 returns SPKI MD5 for imported keys.** The OpenSSH wire-format MD5 is a tempting but wrong shortcut that would cause every fingerprint comparison to mismatch.

**Open questions**

- Should the EC2 adapter send the resolved or configured subnet, or should core stop requiring a subnet lookup?
- How should the adapter satisfy the port’s absence check when the read after key deletion fails?
