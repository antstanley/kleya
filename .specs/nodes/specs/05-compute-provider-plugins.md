# 05 — Compute Provider Plugins (`node-provider/v1`) and `kleya-node-aws`

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** nodes

**Read first:** [`../../cli/specs/02-capability-lifecycle.md`](../../cli/specs/02-capability-lifecycle.md) and [`canonical-types.schema.json`](canonical-types.schema.json).

Compute provisioning for Nodes is implemented by out-of-process Tier 2 plugin binaries named `kleya-node-<provider>` installed in `capabilities.bin_dir`. Plugins communicate with `kleya` CLI over line-delimited UTF-8 JSON-RPC on stdin/stdout (`protocol = "node-provider/v1"`, capped at `FRAME_MAX = 65_536` bytes per line; diagnostic logs write exclusively to stderr).

---

## Wire protocol (`node-provider/v1`)

`kleya` spawns `kleya-node-<provider>` once per provisioning command (after verifying `bin_dir` ownership and non-group/world-writable permissions), sends sequential `NodeProviderRequest` lines with monotonic `id` values, and reads matching `NodeProviderResponse` lines:

| Method (`NodeProviderRequest.kind`) | Purpose | Response (`NodeProviderResponse`) |
|---|---|---|
| `describe-provider` | Returns `NodeProviderInfo` (`provider`, `protocol`, `version`, `backends`) | `provider-info` |
| `enrollment-preflight` | Resolves the backend and the enrollment mode, verifies the cloud prerequisites of both, and returns them with the verified `scope` and, for `secret`, the pinned `delivery_key` | `preflight` |
| `launch` | Validates `NodeLaunchSpec` + opaque `provider_config` (from `[providers.<name>]`), with the binaries of [the release](../../cli/specs/02-capability-lifecycle.md#first-boot-digests) in `release_artifacts`, submits creation (or returns dry-run plan), returns `ProviderNode` | `launched` |
| `wait-running` | Polls `ProviderNodeId` until `ProviderNodeState == "running"` within `timeout_seconds` | `node` |
| `list` | Lists Kleya-managed `ProviderNode` records of every backend in the resolved scope, and names the backends that it could not read | `nodes` |
| `describe` | Fetches one `ProviderNode` by `ProviderNodeId` | `node` |
| `find-by-nonce` | Recovers interrupted launches matching `launch_nonce` | `nodes` |
| `terminate` | Submits authoritative termination for `ProviderNodeId` | `ok` |
| `setup-plan` | Reads what exists and returns the `SetupPlan` for a `SetupSpec`. Changes nothing. An optional method: a provider without it answers `config-invalid` | `setup-plan` |
| `setup-step` | Carries out one step of the plan that this process returned last. Checks the resource again first | `setup-step` |
| `enrollment-seal` | Seals a 32-byte base64 secret for `(delivery_key, host_id, nonce, controller, node_endpoint)` | `sealed` |
| `cancel` | Requests immediate abort of an in-flight `wait-running`, `setup-step` or API poll before EOF teardown | `ok` |

`kleya` runs a plugin with its own environment, except for `enrollment-seal`: that one comes from `kleyad`, whose environment has only [some variables](../../11-credentials-and-sso.md#environment-of-a-daemon), of those for a cloud provider only the ones for AWS. A plugin for another provider has to find its login for this method in files below `HOME` or in a key store, or name what is missing in its error.

On SIGINT, `kleya` writes `cancel`, waits up to 2 seconds for graceful exit, then closes stdin and terminates the child. If that interrupts a launch that is not a dry run, or a termination, stderr says that it may have happened all the same and how to look for it.

The `name` of a `list` request selects the Nodes with exactly that name and is no pattern. `kleya` leaves out every other Node of the answer. `describe` answers `not-found` or `config-invalid` for what is not the ID of a Node, and `kleya` then [looks for a name](../../06-launch-and-connect.md#handle-resolution-connect-node-terminate). After any other error it does not. An answer about another Node to `wait-running` is `Io` (74).

**The end of a Node.** `terminating` and `terminated` mean that a machine will never run again, and `kleya` gives its name to the next one. A machine that is only being stopped is `stopping`. A `not-found` answer to `describe` can carry `scope`, in the form that `ProviderNode` has. It says that this account and region were asked, that they were verified, and that no machine there has this ID. `kleya` may then [remove the record](../../06-launch-and-connect.md#a-machine-that-is-gone) of the Node with its key. A plugin that is not sure leaves `scope` out. `kleya` ignores it with any other code or request, and in an answer with `id` 0. An ID names one machine in all scopes of a provider and is never used again; where the provider's own IDs do not have this property, the plugin puts the place into the ID. `terminate` for a Node that has ended settles what it leaves behind and answers `ok`, also if the Node is not shown as managed any more.

`kleya` escapes every string it prints from a plugin reply. Names, scopes, summaries, versions, messages and `dry_run_summary` should be single lines: a line feed in one is shown as `\n`. A plugin's stderr goes directly to the operator's terminal, so the plugin must escape control characters there itself. `kleya-node-aws` does so with `EscapedWriter`. A reply that is not valid is a protocol failure, `Io` (74).

A plugin answers a line that it cannot read with `config-invalid` and `id` 0. A plugin of another release than `kleya` does so if it does not know a field or misses one: `launch` always has `release_artifacts`, so plugins from before that field refuse it, and nothing is started. `kleya` then says that the plugin is probably of another version, and names `kleya node provider update <provider>`. If it is `kleya` that cannot read an answer, because a later plugin knows a state or a field that it does not know, the command fails with `Io` (74), and the message says the same and names `kleya update`.

A plugin from before [backends](#backends) answers `describe-provider` without them, and `list`, which a launch with `--name` asks first, without `unread`. Each is a reply that is not valid, `Io` (74), so it is found out before anything is started, and the message names `kleya update` as well. For a plugin that Kleya does not publish it also asks for a version that lists its backends. `kleya node provider list` leaves such a plugin out, and any other that gives no valid answer, says so on stderr, and lists the others.

A `kleya` from before backends sends a `launch` without `backend`. It could not read the Node in the reply, and could not list it either. `kleya` always sends the backend that the preflight has settled, so `kleya-node-aws` refuses a `launch` without one with `config-invalid`, also a dry run, and names `kleya update`.

`SetupSpec.release_artifacts` is for a backend that builds something from the binaries. `kleya` sends an empty list while there is none, so a development build can set up as well. A plan has at most `SETUP_STEPS_MAX` (64) steps, and the plugin shortens `detail` until it fits into one line. [`kleya node provider setup` and `teardown`](../../cli/specs/01-command-tree.md#provider-setup) use both methods.

---

## Backends

A provider offers one or more backends: ways to run a Node that share an account and credentials. `NodeProviderInfo.backends` lists them (`BACKENDS_MAX`, 8), with the node kind, enrollment modes and markets of each, and how it holds a Space: `mount`, `copy` or `none`. The first enrollment mode is the default. A provider with one kind of machine lists one backend. It lists only what it can launch.

For a launch, `kleya` passes `--backend` and `--enrollment` to `enrollment-preflight`, and leaves out what was not given. The plugin then uses its configured backend and the first mode of that backend. A backend or mode that it does not have is refused with `config-invalid` and those that it has. The reply says what the launch will use, and `kleya` puts both into `NodeLaunchSpec`, so preflight and launch cannot differ. A reply that differs from what was asked for, or from what `describe-provider` said, is `Io` (74), and nothing is launched. If the reply to `launch` names another backend, the Node runs: `kleya` keeps its binding, and exits with `Io` (74), the ID and the command that ends it. It does the same without a binding if a dry run started a Node. A summary instead of a Node, or an answer about another Node to `wait-running`, is `Io` (74) too.

Size, market and disk are passed on with the launch, and left out if the operator gave none. The plugin, not `kleya`, knows which values a backend takes, and refuses others with `config-invalid` and the valid ones. It never ignores a value.

`kleya` refuses `--space` with `ConfigInvalid` (2) before it launches anything, unless the backend has `spaces: mount`. For such a backend it also leaves the `spaces` capability of `capabilities.enabled` out of the launch, without an error, and stderr says so. It cannot keep a Space as a copy yet, so it treats `copy` like `none`.

`ProviderNode` says what a Node is: `backend`, `node_kind`, `instance_type`, `market`, `started_at`, and `expires_at` if the provider will end it by itself. `reclaimed` is `true` if the provider has stopped or ended the Node because it needed its spot capacity, and is left out otherwise; `kleya-node-aws` goes by the state reasons `Server.SpotInstanceTermination` and `Server.SpotInstanceShutdown` of EC2. Both times are RFC 3339. `kleya list` prints them. `kleya` stores the `node_kind` of the reply in `HostBinding` and never infers it.

`unread` in the reply to `list` or `find-by-nonce` names each backend to which the provider denied access, with a reason of at most `UNREAD_REASON_CHARS_MAX` (512) characters. `kleya` prints it on stderr. Any other failure fails the command, and so does a provider of which no backend can be read, so that a missing Node is never taken for a terminated one. A name is [not looked up](../../06-launch-and-connect.md#handle-resolution-connect-node-terminate) in a list with `unread`, but a launch with a name [goes on](../../06-launch-and-connect.md#names-of-nodes). The reply to `describe` has no `unread`: if the backend that an ID belongs to cannot be read, the plugin answers with an error, or with a `not-found` without `scope`.

---

## Reference AWS provider (`kleya-node-aws`)

`crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:

- **Backends:** `ec2` is the only one. Its node kind is `aws-ec2`, its enrollment modes are `secret` and `fingerprint`, its markets `spot` and `on-demand`, and it mounts Spaces. The code of each backend is behind the trait `ComputeBackend`.
- **Node identifiers:** `i-` and hexadecimal digits. Any other form is refused with `config-invalid` before AWS is asked, and `kleya` then takes the handle for a name. The form of an ID tells the backend, so a Node needs no `--backend` after its launch. A launch refuses a name that has the form of an ID with `config-invalid`, because whoever ends the instance with that ID could end the Node with that name. A `list` by such a name with 8 or more digits, which can be the ID of an instance, finds nothing, so that a Node that has one all the same is known only by its ID. `not-found` has a `scope` only if EC2 answered `InvalidInstanceID.NotFound` and STS has named the account. It has none if EC2 or STS is asked at another endpoint than that of AWS, which the configuration, the environment or the profile can name for one of them alone: an emulator knows no instance of the account whose ID it repeats. EC2's `shutting-down` is `terminating`.
- **Names:** EC2 takes `*` and `?` in a filter for any characters and `\` as an escape, so the plugin compares the `Name` tag of each instance that EC2 returns. The name in a record is that tag, also if somebody changed it to one that `kleya launch` would refuse, as long as it has 1 to 63 bytes without control characters.
- **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `backend` (default `ec2`), `instance_type` (default `m8g.xlarge`), `market` (`spot` / `on-demand`, default `spot`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, default `one-time`, refused in a configuration whose `market` is `on-demand`; `--market on-demand` sets it aside for one launch), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`, by default the one for the architecture of the instance type), `ami_id` (an image in place of the alias), `install_ghostty_terminfo` (`true`), and `account_id`, which pins the account: every command refuses another one before it asks AWS for anything else. `enrollment_key_arn` and `instance_profile_arn`, both or neither, name resources that kleya did not make, for accounts in which an administrator creates them. Without them, the plugin uses those of [setup](#aws-resources). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, profiles, env vars) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.
- **Architecture:** If neither `ami_alias` nor `ami_id` is set, the image is the one for the architecture of the instance type. If one of them is set and does not fit the type, `launch` answers `config-invalid` before anything is created, also for a dry run, and the message names the type, the setting and its value. It does the same if the launch has no binaries for the architecture. The plugin reads the architecture of a type from its name, by the rules that AWS documents (`g` after the generation is Graviton, and `-gb200` and `-verarubin` are NVIDIA CPUs for Arm), because `ec2:DescribeInstanceTypes` is not in the [policy of an operator](../../../docs/aws-setup.md#to-launch-list-and-terminate). That of an `ami_id` comes from `ec2:DescribeImages`. If a name does not follow the rules, or has a suffix that the plugin does not know, nothing is refused, the default alias is `amazon-linux-2023-arm64`, and EC2 decides.
- **Root volume encryption:** Before `RunInstances`, resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` with the size `disk_gib`, which may not be smaller than that of the AMI, and with `Encrypted = true` and `DeleteOnTermination = true` without a custom `KmsKeyId` (selecting the region's AWS-managed `aws/ebs` key). Root filesystems, `/tmp`, and `/var/tmp` remain encrypted at the EBS block layer even in regions where account-level EBS encryption by default is disabled.
- **Zero-ingress networking & tags:** Reuses or creates the egress-only `kleya-service` security group (zero inbound rules), requires IMDSv2, omits EC2 `KeyName` and launch templates, uses `launch_nonce` as the `RunInstances` idempotency `ClientToken`, and tags the instance, its volumes, its network interface, a spot request and the security group with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`. The `Name` of the security group is `kleya-service`, and it also has the [tags of a setup](#ownership). For `on-demand` and `one-time` spot, `InstanceInitiatedShutdownBehavior` is `terminate`, so an instance that shuts itself down leaves no volume behind. For `persistent` spot it stays `stop`, because AWS replaces a terminated instance while the request is open.
- **Termination:** `terminate` cancels the spot request of a Node first and then terminates the instance. It reads the request before that. One that has ended is left alone. So is a `one-time` request without kleya's tag, which starts no second instance. A `persistent` one without the tag, which an earlier version of kleya can have made, is refused with `config-invalid` and the AWS CLI command that adds the tag. If the request cannot be read or cancelled, the instance stays, and the message says so. If EC2 does not know the request, it counts as gone once the instance is `SPOT_REQUEST_VISIBLE_SECONDS` (300) old. If the request had already started another instance, also before an earlier call cancelled it, the answer is `provider`, until that instance ends. The message names it and the command that ends it: `kleya terminate`, or the AWS CLI if it lacks kleya's tags, because AWS does not give an instance the tags of the request that starts it. The plugin does not touch it. To find one that started at the last moment, the plugin reads the request again after the cancellation if the Node has already ended. If EC2 shows a new spot instance without the ID of its request, the instance stays as well. Each failure can be repeated. For an instance that has already ended, `terminate` does all this for the spot request, whether or not the instance still has kleya's tags, and does not call `TerminateInstances`.
- **Account:** `enrollment-preflight` and `launch` fail with `provider` before anything is started if STS does not name the account, in both enrollment modes and also with `--dry-run`. The record on the operator's machine would otherwise not say where the Node is.
- **Unclear launches:** If `RunInstances` gets no answer, a server error or an answer that cannot be used, the message says that a Node may have been started and how to look for it.
- **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret` and `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`), masks OpenSSH units, installs the [sudo rule](../../05-bootstrap-rendering.md#restart-rule) with which `kleyad` restarts capability units, and implements `enrollment-preflight` (STS 12-digit account check, and for `secret` also IAM single-role instance profile check, KMS symmetric key check) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context). The key and instance profile are those that the configuration names, or else those that [setup](#aws-resources) made. The plugin reads the tags of the key, the role and the instance profile before it hands one to an instance: a role of the same name from somebody else could give a Node rights that nobody meant it to have. If one does not exist or lacks kleya's tags, `enrollment-preflight` answers `config-invalid` with the `kleya node provider setup aws` command to run.
- **Version:** Run with the single argument `--version` it prints `kleya-node-aws <version>` and exits without reading stdin. `kleya update` relies on this for release binaries. It is not part of `node-provider/v1`, and third-party plugins need not support it.

---

## AWS resources

`kleya node provider setup aws` creates resources through direct API calls. There is one setup for each account and region, shared by all operators of that account. Names are fixed, so every host finds them without a state file. `<region>` is always the region of the Nodes, also in the name and tags of a bucket that lies in another one. IAM names contain it because IAM is global. `<hash>` is the first 12 hexadecimal digits of `BLAKE3("kleya setup v1" || account || region)`, and `<grant>` the same length of `BLAKE3(bucket || "/" || prefix)`.

| Step | Resource | Name |
|---|---|---|
| `enrollment-key` | KMS key, symmetric, rotation on, with its alias | `alias/kleya-enroll` |
| `node-role` | IAM role, trusted by EC2 | `kleya-node-<region>` |
| `enrollment-policy` | Inline policy on that role | `kleya-enroll` |
| `node-profile` | Instance profile with that role alone | `kleya-node-<region>` |
| `space-bucket` | S3 bucket, with `--space` | `kleya-spaces-<region>-<hash>` |
| `kleya-space-<grant>` | Inline policy on that role, for each `--space` and `--space-access` | `kleya-space-<grant>` |

`--backend` names the backends to set up. The only one is `ec2`, which is also the default. The `kleya-service` security group belongs to a VPC, so the launch creates it, with its tags, in the call that makes it. A group from an earlier version of kleya has no tags. The launch goes on using it if it admits nothing, and a teardown names it as kept.

**Spaces.** `--space NAME` makes the bucket if it is missing and gives every Node of the region access to the prefix `NAME/` in it. `--space-access BUCKET/PREFIX` gives access to a bucket that exists already, in any region and from any source, and changes nothing in that bucket. A second Node region that shares the Spaces of the first uses it with the bucket of the first; `--space` there would make a bucket of its own. Without either option nothing in S3 is asked for, and access that was given before stays. `--space-region` is where a new bucket is made, by default the region of the Nodes, and needs `--space`. The plugin asks S3 where an existing bucket lies, so the option is not needed again; one that names another region is a `conflict`.

### Ownership

Every resource that can carry tags gets `kleya:managed=true`, `kleya:setup=v1` and `kleya:region=<region>`, in the call that creates it, so an interruption never leaves a resource whose owner is unknown. An alias and an inline policy carry no tags, and belong to their key and role.

| Found under the name | Step |
|---|---|
| Nothing | `create` |
| A resource with the three tags, as specified | `keep` |
| A resource with the three tags that differs in a field that setup owns | `update`, naming what changes |
| A resource without the tags, or with those of another region | `conflict`. The message gives the AWS CLI command that adds the tags and so hands the resource over |
| A resource with a higher version in `kleya:setup` | `conflict`: a newer kleya made it, and this one must be updated. The message has no command that adds the tags, because that would put the older version on it |
| A key with the tags that is disabled or scheduled for deletion | `update`: cancel the deletion, which leaves the key disabled, and enable it |
| No alias, but a key with the tags | `update`: use the oldest such key that is enabled, or else the oldest of all, and create the alias |
| The alias on a key without the tags, or on one that cannot seal | `conflict` |
| An instance profile with another role in it | `conflict` |
| A bucket that S3 refuses to the account (`403`), because it is another account's or the operator lacks `s3:ListBucket` | `conflict`. S3 does not say which |
| The bucket with a lifecycle rule of others that would delete, archive or no longer restore objects of a Space in the plan | `conflict`. Setup does not change rules of others |
| `--space-access` to a bucket that does not exist | `conflict`: whoever makes one of that name would get what the Nodes write |

Setup compares and changes only the fields that it owns. Tags and policies that others added stay, also a key policy, which setup does not read. The bucket policy and the lifecycle rules are written as a whole, so setup reads them and writes back those of others, and the plan says if the policy has statements of others. Every S3 call except `CreateBucket` carries the expected bucket owner. The tags are therefore a matter of trust: whoever may write them can offer a key or role of their own. Commands in messages name the profile of the operator, because the same names can exist in the account of another profile. Reads page to the end. An answer that cannot be read, or access that is denied, is an error and never counts as "nothing". The one exception is a key whose tags may not be read while setup looks for one without its alias: it is not kleya's, and the plan says how many there are.

### Specified state

- **Key policy:** the default one, which leaves access to IAM policies of the account.
- **Trust policy of the role:** `sts:AssumeRole` for `ec2.amazonaws.com` alone, and in the partition `aws-cn` for `ec2.amazonaws.com.cn`.
- **Partition:** ARNs take the partition from the caller's ARN.
- **Bucket:** all four public access blocks, `BucketOwnerEnforced`, default encryption `SSE-S3`, a bucket policy that denies requests without TLS, versioning on, and lifecycle rules that end unfinished multipart uploads after `MULTIPART_ABORT_DAYS` (7), and delete versions `SPACE_VERSION_DAYS` (14) after something replaced or deleted them, with the delete markers that remain. No rule expires a current object, because [Spaces relies on that](../../spaces/specs/03-sparse-storage-and-s3.md#assumptions-and-open-questions).

`kleya-enroll`, which lets an instance open only what was sealed for itself:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Action": "kms:Decrypt",
    "Resource": "<key-arn>",
    "Condition": {
      "Null": { "ec2:SourceInstanceArn": "false" },
      "StringEquals": {
        "kms:EncryptionContext:instance": "${ec2:SourceInstanceArn}",
        "kms:EncryptionContext:purpose": "kleya/enroll/1"
      }
    }
  }]
}
```

`kleya-space-<grant>`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
      "Resource": "arn:<partition>:s3:::<bucket>/<prefix>/*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:<partition>:s3:::<bucket>",
      "Condition": { "StringLike": { "s3:prefix": ["<prefix>/*"] } }
    }
  ]
}
```

The role has at most `SPACE_GRANTS_MAX` (16) such policies. IAM allows `ROLE_INLINE_POLICY_CHARS_MAX` (10,240) characters, without white space, for all inline policies of a role, and long names reach that earlier. The plugin counts them, also those that others added, and answers `config-invalid` before anything changes. S3 directory buckets are refused, because Spaces cannot use them.

**What a hostile Node can do.** All Nodes of a region share the role. Each can read, overwrite and delete the stored objects of every Space that the role reaches, also of one that is not attached to it. Without the keys of that Space it cannot read their content or forge a record, but it can make the Space unusable. In the bucket that setup made, the versions remain, because no policy of kleya allows `s3:DeleteObjectVersion` or a change of the bucket. An administrator can restore them for `SPACE_VERSION_DAYS`. For a bucket from elsewhere, the plan says if versioning is off or cannot be read. The role reaches no other AWS service apart from `kms:Decrypt` on envelopes sealed for the calling instance.

### Applying

- **Order.** A resource is created after everything that it refers to.
- **Check again.** Before a step changes something, the plugin reads all of them again and plans anew. If the resource is already as the step would leave it, the step is done. If another action would now be needed than the one that was shown, it answers `conflict` and changes nothing. A new instance profile that lacks only its role, and a new bucket that lacks only settings, are the rest of their own step. So is an `update` of the bucket that needs only some of the settings that were shown, because S3 was busy after the first or another setup wrote the others. Access to a bucket from elsewhere is given only if S3 still says the same about that bucket: it can have gone to another account since the plan. An `update` of the key is done only if the alias is on the key that was shown: the policy names that one.
- **Two operators at once.** `EntityAlreadyExists`, `ConcurrentModification`, `AlreadyExistsException`, `BucketAlreadyOwnedByYou`, `OperationAborted` and `LimitExceeded` for the role of a profile lead to a new reading and never to an error by themselves. If the alias turns out to exist after this process has created a key, the step reads where it points. If that is another key, the step schedules the deletion of its own after `KMS_DELETION_WINDOW_DAYS` (30) and checks the other one. If it is its own key, because the other operator found it first, the step is done.
- **The bucket.** `CreateBucket` carries the tags and `BucketOwnerEnforced`, and S3 blocks public access to a new bucket from the start. In `us-east-1` it answers a second call by the owner with success, so its answer proves nothing: the step reads the bucket again and checks the tags before it writes a setting. `BucketAlreadyExists` is a `conflict`. Settings that keep others out are written first, and access is given only once the bucket is as specified. S3 can refuse a name with `OperationAborted` for a while after a bucket of that name was deleted. It can take `VERSIONING_PROPAGATION_MINUTES` (15) to turn versioning on everywhere, and answer `404` for a new object until then. If the setup turned it on, the plan says to wait that long before the first `kleya space init`.
- **A lost reply.** `CreateKey` has no client token, so the SDK does not repeat it. A key that exists all the same has the tags, and the next setup uses it, unless another key has the alias by then. If KMS refuses to schedule the deletion of a spare key because of its state, the plugin reads that state: a key that is `PendingDeletion` was given up by the call whose reply was lost.
- **AWS takes time.** A new key, role or profile can be unknown for some seconds, and KMS can show an alias before the tags of its key. Only the errors that say so are retried, for at most `IAM_PROPAGATION_SECONDS_MAX` (60) in one step. `launch` does the same when `RunInstances` does not know the instance profile or its role yet, with the same client token. It waits up to `SECURITY_GROUP_VISIBLE_SECONDS_MAX` (30) for a new security group.
- **Partial failure.** The message names what exists by then, also after `cancel`. For a key that has no alias yet, it gives the command that gives up the key, because no later setup looks for it once another key has the alias. A step that fails can be repeated.

### Removing

`kleya node provider teardown aws` removes what a setup and the launches made for the Nodes of a region. The step IDs are those of the setup, with the ID of the resource behind `security-group-` and `enrollment-key-`, because there can be several.

- **Nodes first.** An instance with `kleya:managed=true` in any state but `terminated`, also one that this version does not know, stops the plan with `config-invalid`. So does a spot request with that tag that is not `cancelled`, `closed` or `failed`, unless its instance is already named: a persistent one outlives its instance and starts another. The message has the commands that end both. Each step asks again, because a new Node needs the role and the key. With `--space-access` nothing is asked.
- **Instances of others.** An instance without that tag that uses the instance profile `kleya-node-<region>` would lose its role, so it stops the plan and each step in the same way, in the same states. The message names it and says that kleya did not start it. The plugin asks `DescribeInstances` for the ARN of the profile, which finds the profile that an instance has now, also if it got that after its launch. No further permission is needed. If the profile of that name lacks kleya's tags, a teardown does not remove it, and its instances do not count. An instance that a persistent spot request of kleya started later can lack the tag; then both the request and the instance are named. A teardown does not look for instances in other regions, or for launch templates, Auto Scaling groups and spot requests of others that name the profile.
- **Only with the tags.** What is not kleya's by the [tags](#ownership) stays: the step is `keep` and says why. No message offers to hand such a resource over, because that would delete it. What a newer kleya made is a `conflict`: this one does not know what else belongs to it.
- **Order.** The policies for the bucket of the setup, the other policies for Spaces, `kleya-enroll`, the instance profile after its role was taken out, the role, the security groups, the bucket, the keys. The policies that name the bucket go first, so that no Node keeps rights to a name that somebody else could take.
- **Things that others added.** A role with an attached managed policy, with an inline policy whose name is not one of kleya's, or in an instance profile that is not kleya's, is a `conflict`, and so is a profile with another role. The message has the command that removes it.
- **A policy for a Space** goes if its text still names the bucket and prefix whose hash is its name. Otherwise it is a `conflict`: nobody could give the same access again.
- **The bucket.** `--delete-space-bucket` takes only the name that a setup of this account and region gives. The plugin reads one page of its versions and of its unfinished uploads. Any object, version, delete marker or upload, or a page that is not the last, is a `conflict`. An empty bucket is deleted with `DeleteBucket`, which S3 refuses if an object has arrived since. Without the option, the plugin does not look into the bucket, and `keep` says that it costs what it stores.
- **The key.** `--delete-enrollment-key` schedules the deletion after `KMS_DELETION_WINDOW_DAYS` (30) of every key with the three tags that is of the kind that a setup makes, and then deletes the alias if it names that key. Until then, a setup cancels the deletion of one key, the oldest. For any other, the step has the command that does. A kept key costs about one US dollar a month, and the plan says so. How many keys have tags that cannot be read is said at the end.
- **Security groups.** Something that still uses a group makes EC2 answer `DependencyViolation`, and the step is `pending`. The message has the command that shows what it is.
- **Check again.** Each step reads its resource again. One that is gone is done. One that is no longer kleya's, holds something, or got something of others is a `conflict`, and nothing is changed. `DeleteConflict`, `ConcurrentModification`, `OperationAborted`, `BucketNotEmpty` and `KMSInvalidStateException` lead to a new reading, for at most `IAM_PROPAGATION_SECONDS_MAX` (60).
- **The way back.** The last lines name the `setup` command with a `--space-access` for each access that goes, or a `--space` if the bucket goes or is gone. An access to the bucket that `--space` cannot name, such as `team/work`, stands beside a `--space`, or else in a line of its own, because only `--space` makes the bucket. Access to another bucket that does not exist is left out and named, because a setup refuses it. The plugin asks S3 for that whether each bucket exists.

A role of another region can have access to the bucket, given with `--space-access` there. The plugin does not look for it, and the step for the bucket says so.

### Permissions of the operator

Launching needs far less than setting up. [`docs/aws-setup.md`](../../../docs/aws-setup.md#permissions) has a policy for each, and one for tearing down.

**Setup is for administrators.** Whoever may create a role, write its policy and pass it to an instance can give an instance any right in the account. No limit on names changes that. The launch policy has none of these rights: it passes only `role/kleya-node-<region>`, only to EC2.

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
- *Backends inside one provider.* **`--backend` on `aws`, not further providers.** Backends of one cloud share the account, the configuration, the setup and the list. A plugin for each would show as many lists and add release binaries.
- *`--instance-type` names the size on every backend.* **No second flag.** The value has the form that the backend uses.

- *No state file.* **Names and tags say what exists.** A state file can be lost, can disagree with the account, and would have to be shared between operators.
- *Tags before names.* **A resource without kleya's tags is never changed, whatever its name.** The operator can tag it and thereby hand it over.
- *`kleya-node-aws` makes the bucket too.* **One plugin owns the whole graph.** The Node role must name the bucket, and `kleya` may not link the S3 SDK. `kleya-spaced` has that SDK, but would then need IAM or a second plan. The plugin never reads or writes an object of a Space.
- *Versions in the bucket.* **On, for 14 days.** A Node can delete everything that the shared role reaches, and nothing else brings it back. What `kleya space gc` removes and what a lease replaces cost storage for that long.
- *A `403` is a conflict.* **Setup does not guess whose bucket it is.** S3 gives the same answer for the bucket of another account and for a missing right. Either way nothing changes, and the plan names both.
- *Direct API calls.* **No CloudFormation.** A stack would add its own failure states and another set of permissions.
- *One Node role for a region.* **Not one for each Node.** A role for each launch would put `iam:CreateRole`, and with it the whole account, in the hands of everyone who launches.
- *Fixed names for resources, configured ARNs for others.* **The environment variables are gone.** Two ways to say the same thing are enough.

- *A state of its own for the end.* **`terminating`.** EC2's `shutting-down` was reported as `stopping`, like a Node that will come back.

**Open questions**

- (None at this stage.)
