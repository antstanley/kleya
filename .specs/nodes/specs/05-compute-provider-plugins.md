# 05 — Compute Provider Plugins (`node-provider/v1`) and `kleya-node-aws`

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** nodes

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

On SIGINT, `kleya` writes `cancel`, waits up to 2 seconds for graceful exit, then closes stdin and terminates the child. If that interrupts a launch that is not a dry run, or a termination, stderr says that it may have happened all the same and how to look for it.

The `name` of a `list` request selects the Nodes with exactly that name and is no pattern. `kleya` leaves out every other Node of the answer. `describe` answers `not-found` or `config-invalid` for what is not the ID of a Node, and `kleya` then [looks for a name](../../06-launch-and-connect.md#handle-resolution-connect-node-terminate). After any other error it does not. An answer about another Node to `wait-running` is `Io` (74).

`kleya` escapes every string it prints from a plugin reply. Names, scopes, summaries, versions, messages and `dry_run_summary` should be single lines: a line feed in one is shown as `\n`. A plugin's stderr goes directly to the operator's terminal, so the plugin must escape control characters there itself. `kleya-node-aws` does so with `EscapedWriter`. A reply that is not valid is a protocol failure, `Io` (74).

A plugin answers a line that it cannot read with `config-invalid` and `id` 0. A plugin of another release than `kleya` does so if it does not know a field or misses one: `launch` always has `release_artifacts`, so plugins from before that field refuse it, and nothing is started. `kleya` then says that the plugin is probably of another version, and names `kleya node provider update <provider>`.

---

## Reference AWS provider (`kleya-node-aws`)

`crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:

- **Node identifiers:** `i-` and hexadecimal digits. `describe` refuses any other form with `config-invalid` before AWS is asked, and `kleya` then takes the handle for a name. A launch refuses a name that has the form of an ID with `config-invalid`, because whoever ends the instance with that ID could end the Node with that name. A `list` by such a name with 8 or more digits, which can be the ID of an instance, finds nothing, so that a Node that has one all the same is known only by its ID.
- **Names:** EC2 takes `*` and `?` in a filter for any characters and `\` as an escape, so the plugin compares the `Name` tag of each instance that EC2 returns. The name in a record is that tag, also if somebody changed it to one that `kleya launch` would refuse, as long as it has 1 to 63 bytes without control characters.
- **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `instance_type` (default `m8g.xlarge`), `market` (`spot` / `on-demand`, default `spot`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, default `one-time`, refused in a configuration whose `market` is `on-demand`; `--market on-demand` sets it aside for one launch), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), and `install_ghostty_terminfo` (`true`). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, profiles, env vars) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.
- **Root volume encryption:** Before `RunInstances`, resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` with the size `disk_gib`, which may not be smaller than that of the AMI, and with `Encrypted = true` and `DeleteOnTermination = true` without a custom `KmsKeyId` (selecting the region's AWS-managed `aws/ebs` key). Root filesystems, `/tmp`, and `/var/tmp` remain encrypted at the EBS block layer even in regions where account-level EBS encryption by default is disabled.
- **Zero-ingress networking & tags:** Reuses or creates the egress-only `kleya-service` security group (zero inbound rules), requires IMDSv2, omits EC2 `KeyName` and launch templates, uses `launch_nonce` as the `RunInstances` idempotency `ClientToken`, and tags the instance, its volumes, its network interface, a spot request and the security group with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`. The `Name` of the security group is `kleya-service`. For `on-demand` and `one-time` spot, `InstanceInitiatedShutdownBehavior` is `terminate`, so an instance that shuts itself down leaves no volume behind. For `persistent` spot it stays `stop`, because AWS replaces a terminated instance while the request is open.
- **Termination:** `terminate` cancels the spot request of a Node first and then terminates the instance. It reads the request before that. One that has ended is left alone. So is a `one-time` request without kleya's tag, which starts no second instance. A `persistent` one without the tag, which an earlier version of kleya can have made, is refused with `config-invalid` and the AWS CLI command that adds the tag. If the request cannot be read or cancelled, the instance stays, and the message says so. If EC2 does not know the request, it counts as gone once the instance is `SPOT_REQUEST_VISIBLE_SECONDS` (300) old. If the request had already started another instance, also before an earlier call cancelled it, the answer is `provider`, until that instance ends. The message names it and the command that ends it: `kleya terminate`, or the AWS CLI if it lacks kleya's tags, because AWS does not give an instance the tags of the request that starts it. The plugin does not touch it. To find one that started at the last moment, the plugin reads the request again after the cancellation if the Node has already ended. If EC2 shows a new spot instance without the ID of its request, the instance stays as well. Each failure can be repeated.
- **Unclear launches:** If `RunInstances` gets no answer, a server error or an answer that cannot be used, the message says that a Node may have been started and how to look for it.
- **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret` and `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`), masks OpenSSH units, installs the [sudo rule](../../05-bootstrap-rendering.md#restart-rule) with which `kleyad` restarts capability units, and implements `enrollment-preflight` (STS 12-digit account check, IAM single-role instance profile check, KMS symmetric key check via `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).
- **Version:** Run with the single argument `--version` it prints `kleya-node-aws <version>` and exits without reading stdin. `kleya update` relies on this for release binaries. It is not part of `node-provider/v1`, and third-party plugins need not support it.

---

## AWS capacity and quota errors

| Code | EC2 |
|---|---|
| `capacity` | `InsufficientInstanceCapacity`, `InsufficientFreeAddressesInSubnet`, `SpotMaxPriceTooLow` |
| `quota` | `VcpuLimitExceeded`, `InstanceLimitExceeded`, `MaxSpotInstanceCountExceeded` |

`capacity` means that the provider has no room now, and that the same request may succeed later, elsewhere, with another size or in another market. `quota` means that a limit of the account is reached. The plugin uses each only for an error of the provider that means this and nothing else.

The message names the size, market, region and zone, and what to change. A quota message has the code to ask an increase for: `L-1216C47A` for on-demand and `L-34B43A08` for spot instances. These two cover the instance families A, C, D, H, I, M, R, T and Z. For any other family the message names no code, because each has its own. The plugin does not try another zone, size or market by itself. EC2 documents that the spot request stays open after `SpotMaxPriceTooLow`, so that it can start an instance later. That message therefore also has the command that finds the request.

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
