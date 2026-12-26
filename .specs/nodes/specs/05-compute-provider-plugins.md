# 05 — Compute Provider Plugins (`node-provider/v1`) and `kleya-node-aws`

**Status:** Draft · **Date:** 2026-12-26 · **Owner:** Ant Stanley · **Scope:** nodes

**Read first:** [`../../cli/specs/02-capability-lifecycle.md`](../../cli/specs/02-capability-lifecycle.md) and [`canonical-types.schema.json`](canonical-types.schema.json).

Compute provisioning for Nodes is implemented by out-of-process Tier 2 plugin binaries named `kleya-node-<provider>` installed in `capabilities.bin_dir`. Plugins communicate with `kleya` CLI over line-delimited UTF-8 JSON-RPC on stdin/stdout (`protocol = "node-provider/v1"`, capped at `FRAME_MAX = 65_536` bytes per line; diagnostic logs write exclusively to stderr).

---

## Wire protocol (`node-provider/v1`)

`kleya` spawns `kleya-node-<provider>` once per provisioning command (after verifying `bin_dir` ownership and non-group/world-writable permissions), sends sequential `NodeProviderRequest` lines with monotonic `id` values, and reads matching `NodeProviderResponse` lines:

| Method (`NodeProviderRequest.kind`) | Purpose | Response (`NodeProviderResponse`) |
|---|---|---|
| `describe-provider` | Returns `NodeProviderInfo` (`provider`, `protocol`, `version`, `node_kinds`, `enrollment_modes`) | `provider-info` |
| `enrollment-preflight` | Verifies cloud prerequisites for `--enrollment secret` and returns pinned `delivery_key` + verified `scope` | `preflight` |
| `launch` | Validates `NodeLaunchSpec` + opaque `provider_config` (from `[providers.<name>]`), with the binaries of [the release](../../cli/specs/02-capability-lifecycle.md#first-boot-digests) in `release_artifacts`, submits creation (or returns dry-run plan), returns `ProviderNode` | `launched` |
| `wait-running` | Polls `ProviderNodeId` until `ProviderNodeState == "running"` within `timeout_seconds` | `node` |
| `list` | Lists Kleya-managed `ProviderNode` records in the resolved scope | `nodes` |
| `describe` | Fetches one `ProviderNode` by `ProviderNodeId` | `node` |
| `find-by-nonce` | Recovers interrupted launches matching `launch_nonce` | `nodes` |
| `terminate` | Submits authoritative termination for `ProviderNodeId` | `ok` |
| `enrollment-seal` | Seals a 32-byte base64 secret for `(delivery_key, host_id, nonce, controller, node_endpoint)` | `sealed` |
| `cancel` | Requests immediate abort of an in-flight `wait-running` or API poll before EOF teardown | `ok` |

On SIGINT, `kleya` writes `cancel`, waits up to 2 seconds for graceful exit, then closes stdin and terminates the child.

`kleya` escapes every string it prints from a plugin reply. Names, scopes, summaries, versions, messages and `dry_run_summary` should be single lines: a line feed in one is shown as `\n`. A plugin's stderr goes directly to the operator's terminal, so the plugin must escape control characters there itself. `kleya-node-aws` does so with `EscapedWriter`. A reply that is not valid is a protocol failure, `Io` (74).

---

## Reference AWS provider (`kleya-node-aws`)

`crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:

- **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `instance_type` (default `m8g.xlarge`), `market` (`spot` / `on-demand`, default `spot`), `spot_type` (`one-time` / `persistent`), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), and `install_ghostty_terminfo` (`true`). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, profiles, env vars) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.
- **Root volume encryption:** Before `RunInstances`, resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` setting `Encrypted = true` and `DeleteOnTermination = true` without a custom `KmsKeyId` (selecting the region's AWS-managed `aws/ebs` key). Root filesystems, `/tmp`, and `/var/tmp` remain encrypted at the EBS block layer even in regions where account-level EBS encryption by default is disabled.
- **Zero-ingress networking & tags:** Reuses or creates the egress-only `kleya-service` security group (zero inbound rules), requires IMDSv2, omits EC2 `KeyName` and launch templates, uses `launch_nonce` as the `RunInstances` idempotency `ClientToken`, and tags instances with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`.
- **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret` and `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`), masks OpenSSH units, installs the [sudo rule](../../05-bootstrap-rendering.md#restart-rule) with which `kleyad` restarts capability units, and implements `enrollment-preflight` (STS 12-digit account check, IAM single-role instance profile check, KMS symmetric key check via `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).
- **Version:** Run with the single argument `--version` it prints `kleya-node-aws <version>` and exits without reading stdin. `kleya update` relies on this for release binaries. It is not part of `node-provider/v1`, and third-party plugins need not support it.

---

## Assumptions and open questions

**Assumptions**

- A 2–5 ms local process spawn for `kleya-node-<provider>` is negligible compared to cloud control-plane API latencies (150 ms to 15 s).
- Third-party providers (Hetzner, GCP, Proxmox, Docker, Tart) can be implemented in any language speaking line-delimited `node-provider/v1` UTF-8 JSON over stdin/stdout.
- Installed plugins are programs the operator chose to run with their own privileges. What a plugin writes to stderr is its responsibility.

**Decisions**

- *Child stderr.* **Inherited, not relayed through `kleya`.** First-party children use the same writer. A relay would add buffering and could lose the last lines of a failing plugin.
- *Stdio JSON-RPC (`node-provider/v1`) over compile-time Cargo features or dynamic `.so` plugins.* **Run compute providers as short-lived out-of-process child binaries discovered in trusted `bin_dir`.** Eliminates cloud compute SDKs from `kleya` CLI, preserves `unsafe_code = "forbid"`, isolates Spaces from compute providers completely, and allows third-party providers without recompiling Kleya.
- *Keep AWS root volume encryption in `kleya-node-aws`.* **Apply AWS-managed EBS root encryption uniformly on all EC2 launches.** Protects `/tmp`, `/var/tmp`, and Node root volumes regardless of whether Spaces is enabled.

**Open questions**

- (None at this stage.)
