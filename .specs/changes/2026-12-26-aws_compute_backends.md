# Change: More AWS compute backends for Nodes

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, core, cli

`kleya launch --backend ec2|fargate|microvm` will place a Node on an EC2 instance, an ECS Fargate task or an AWS Lambda MicroVM. The same `list`, `connect`, `node`, `cap` and `terminate` commands work on all three. EC2 gains a disk size, clear capacity and quota errors, and complete tags. Fargate and MicroVM Nodes prove their identity through a channel that AWS ties to the task or VM, and run without systemd under a small supervisor in `kleyad`. Spaces work on EC2. On the other two they stay refused until the separate change `2026-12-26-space_without_mount` ships, which keeps a workspace as a copy on the local disk. The account resources come from [AWS resource setup and teardown](2026-12-26-aws_resource_setup.md).

---

## Motivation

A Node is an EC2 instance today. It takes about two minutes to start, and its root disk has the 8 GB of the AMI, which is too small to build a real repository. EC2 on-demand exists as `--market on-demand`, but a launch that AWS refuses for lack of capacity or quota shows as a general provider error. A persistent spot Node cannot be terminated for good: AWS starts another instance for the open spot request.

Fargate needs no instance type and no AMI, and has a separate quota. MicroVMs start from a snapshot in which the tools are already installed. Neither has an instance metadata service with a signed identity, a supervisor, or a way for an operator to log in and read a fingerprint. This change supplies what each lacks and says where a backend cannot do what EC2 does. What it says about the behaviour of Fargate and MicroVMs was measured on 2026-12-26 in two regions, unless the text names a document or an [assumption](#assumptions-and-open-questions).

---

## What each backend can do

| | `ec2` | `fargate` | `microvm` |
|---|---|---|---|
| Node kind | `aws-ec2` | `aws-fargate` | `aws-microvm` |
| Size (`--instance-type`) | EC2 type, `m8g.xlarge` | `<n>vcpu-<n>gb`, `4vcpu-16gb` | `0.5gb`, `1gb`, `2gb`, `4gb`, `8gb` |
| Market | `spot`, `on-demand` | `spot` (`FARGATE_SPOT`), `on-demand` | None |
| Disk | 8–16,384 GiB, default 100 | 21–200 GiB, default 100 | Fixed by size: 125 GB at `8gb`, 32 GB at `2gb` |
| Longest life | Unlimited | Unlimited on-demand | 8 hours |
| Spaces | Mounted | None yet; later as a [copy](#spaces-as-local-copies) | None yet; later as a [copy](#spaces-as-local-copies) |
| `sudo` for the development user | Yes | Yes | No: AWS sets `NoNewPrivs` |
| Direct UDP paths | Yes | Yes | No, relays only |
| Enrollment | `secret`, `fingerprint` | `attested` | `attested` |
| Inbound network | None | None | HTTPS endpoint of AWS, by token, to every port |
| Stop and start again | No | No | No |

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Add backends, `attest`, richer `ProviderNode`, error codes; specify the three AWS backends |
| [`nodes/specs/00-overview.md`](../nodes/specs/00-overview.md) | Add the node kinds |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Give the readiness default of the new kinds |
| [`core/specs/00-overview.md`](../core/specs/00-overview.md) | Name the other use of the enrollment helper |
| [`core/specs/01-identity-and-enrollment.md`](../core/specs/01-identity-and-enrollment.md) | Add attested fingerprints and the workload commands of `kleya-enroll-aws` |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | Add supervision without systemd |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | Describe the launch with a backend |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--backend`, `--disk`, `--enrollment attested` |
| [`03-configuration.md`](../03-configuration.md) | Add the backend settings |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Render for containers |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Add defaults and the attested step |
| [`07-error-model.md`](../07-error-model.md) | Add exit codes 71 and 72 |
| [`08-testing.md`](../08-testing.md) | Add coverage |
| [`00-overview.md`](../00-overview.md) | Name the backends; state what is shown about cost |
| [`architecture-principles.md`](../architecture-principles.md) | Extend the roles of `kleya-node-aws` and `kleya-enroll-aws` |
| Schemas of [`nodes`](../nodes/specs/canonical-types.schema.json), [`core`](../core/specs/canonical-types.schema.json) and [global](../canonical-types.schema.json) | See [Type changes](#type-changes) |

User documentation changes in the same delivery: [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/capabilities.md`](../../docs/capabilities.md), [`docs/architecture.md`](../../docs/architecture.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md), `docs/aws-setup.md` and [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md) with its evals.

---

## Proposed changes

### `nodes/specs/05-compute-provider-plugins.md` → Wire protocol (`node-provider/v1`) (Modify)

Current text:

> | `describe-provider` | Returns `NodeProviderInfo` (`provider`, `protocol`, `version`, `node_kinds`, `enrollment_modes`) | `provider-info` |
> | `enrollment-preflight` | Verifies cloud prerequisites for `--enrollment secret` and returns pinned `delivery_key` + verified `scope` | `preflight` |

New text:

> | `describe-provider` | Returns `NodeProviderInfo` (`provider`, `protocol`, `version`, `backends`) | `provider-info` |
> | `enrollment-preflight` | Resolves the backend and the enrollment mode, verifies the cloud prerequisites of both, and returns them with the verified `scope` and, for `secret`, the pinned `delivery_key` | `preflight` |
> | `attest` | For a backend with `attested`: waits until the Node has published its fingerprint on the channel that the provider ties to `ProviderNodeId`, and returns it | `attested` |

Current text:

> | `list` | Lists Kleya-managed `ProviderNode` records in the resolved scope | `nodes` |

New text:

> | `list` | Lists Kleya-managed `ProviderNode` records of every backend in the resolved scope, and the backends that it could not read | `nodes` |

### `nodes/specs/05-compute-provider-plugins.md` → Backends (Add)

A new section after "Wire protocol":

> ## Backends
>
> A provider offers one or more backends: ways to run a Node that share an account and credentials. `NodeProviderInfo.backends` lists them, with the node kind, enrollment modes and markets of each, and how it holds a Space: `mount`, `copy` or `none`. The first enrollment mode is the default. A provider with one kind of machine lists one backend.
>
> `kleya` passes `--backend` as `NodeLaunchSpec.backend`, or null for the plugin to use its configured one. Size, market and disk are passed the same way. The plugin, not `kleya`, knows which values a backend takes, and refuses others with `config-invalid` and the list of valid ones. It never ignores a value.
>
> `kleya` refuses `--space` and the `spaces` capability for a backend with `spaces: none` before it launches anything. The capability is dropped without an error if it comes from `capabilities.enabled` and not from the command line, and stderr says so.
>
> `ProviderNode` says what a Node is: `backend`, `node_kind`, `instance_type`, `market`, `started_at`, and `expires_at` if the provider will end it by itself. `kleya list` prints them. `kleya` stores the `node_kind` of the reply in `HostBinding` and never infers it.
>
> **Errors.** `capacity` means that the provider has no room now, and that the same request may succeed later, elsewhere, with another size or in another market. `quota` means that a limit of the account is reached, and names the limit and its code. The plugin uses each only for an error of the provider that means this and nothing else.

### `nodes/specs/05-compute-provider-plugins.md` → Reference AWS provider (`kleya-node-aws`) (Modify)

Current text:

> `crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:

New text:

> `crates/kleya-node-aws` compiles the AWS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes. It has the backends `ec2`, `fargate` and `microvm`. The bullets below describe `ec2` and what all three share; the others follow in sections of their own.

Current text, in "Provider configuration":

> `market` (`spot` / `on-demand`, default `spot`), `spot_type` (`one-time` / `persistent`),

New text:

> `backend` (default `ec2`), `market` (`spot` / `on-demand`, default `spot`; not used by `microvm`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, default `one-time`, refused in a configuration whose `market` is `on-demand`; `--market on-demand` sets it aside for one launch),

Current text:

> resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` setting `Encrypted = true`

New text:

> resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` with the size `disk_gib`, which may not be smaller than that of the AMI, and with `Encrypted = true`

Current text:

> and tags instances with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`.

New text:

> and tags the instance, its volumes, its network interface, a spot request and the security group with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`. For `on-demand` and `one-time` spot, `InstanceInitiatedShutdownBehavior` is `terminate`, so an instance that shuts itself down leaves no volume behind. For `persistent` spot it stays `stop`, because AWS replaces a terminated instance while the request is open. `terminate` therefore cancels the spot request of a Node first and then terminates the instance. It reads the request before that. One that has ended is left alone. So is a `one-time` request without kleya's tag, which starts no second instance. A `persistent` one without the tag, which an earlier version of kleya can have made, is refused with `config-invalid` and the AWS CLI command that adds the tag. If the request cannot be read or cancelled, the instance stays, and the message says so. If the request had already started another instance, the message names it and the command that ends it.

### `nodes/specs/05-compute-provider-plugins.md` → Identity and lookup (Add)

A new section after "Reference AWS provider":

> ## AWS Node identifiers and lookup
>
> | Form of `ProviderNodeId` | Backend |
> |---|---|
> | `i-` and hexadecimal digits | `ec2` |
> | 32 lowercase hexadecimal digits: the task ID | `fargate` |
> | `microvm-` and a UUID | `microvm` |
>
> Any other form is refused with `config-invalid`.
>
> | State | `ec2` | `fargate` (`lastStatus`) | `microvm` |
> |---|---|---|---|
> | `pending` | `pending` | `PROVISIONING`, `PENDING`, `ACTIVATING` | `PENDING` |
> | `running` | `running` | `RUNNING` | `RUNNING` |
> | `stopping` | `shutting-down`, `stopping` | `DEACTIVATING`, `STOPPING`, `DEPROVISIONING` | `SUSPENDING`, `TERMINATING` |
> | `stopped` | `stopped` | — | `SUSPENDED` |
> | `terminated` | `terminated` | `STOPPED`, `DELETED` | `TERMINATED` |
>
> `wait-running` ends at once with `provider` and the reason that AWS gives if the state is one from which the Node will not start.
>
> **What makes a Node managed.** On EC2 it is the tag. A Fargate task is managed if it runs in the `kleya` cluster of setup and its task definition family begins with `kleya-node-`. The name is in a tag, and also in the container override that `DescribeTasks` returns, because AWS documents that it deletes the tags of a stopped task. A MicroVM cannot carry tags or a name. It is managed if it runs from an image that carries kleya's tags, and nothing but `kleya launch` runs those images. Its name is known only to the host that launched it, from its `HostBinding`; other hosts see the ID.
>
> **`list`** reads EC2 with the tag filter, Fargate with `ListTasks` for `RUNNING` in the cluster and `DescribeTasks`, and MicroVMs with `ListMicrovms` for each tagged image. It leaves out MicroVMs that are `TERMINATED`, which AWS still returns for half an hour and more. `describe` shows them, with the reason. A backend that was never set up has none. If AWS denies access to a backend, the reply names it in `unread`, `kleya` prints that on stderr, and the rest is listed. Any other failure fails the command, so that a missing Node is never taken for a terminated one.
>
> **`find-by-nonce`** uses the client token on EC2 and `startedBy` on Fargate, where it asks for `RUNNING` and for `STOPPED` tasks. A MicroVM cannot be found this way, and the answer is empty. A `RunMicrovm` whose reply is lost is repeated with the same client token and returns the same VM. That answer always says `PENDING`, also for a VM that has ended, so `GetMicrovm` follows. A MicroVM that is lost all the same appears in `list` and ends by itself at its time limit.

### `nodes/specs/05-compute-provider-plugins.md` → Fargate backend (Add)

> ## Fargate backend
>
> - **Resources.** [Setup](#aws-resources) with `--backend fargate` creates the ECS cluster `kleya` with the capacity providers `FARGATE` and `FARGATE_SPOT`, the log group `/kleya/fargate/<region>` with a retention of `FARGATE_LOG_RETENTION_DAYS` (7), and the execution role `kleya-fargate-<region>`, which may only create streams and put events in that group. The task has no task role, and therefore no AWS credentials. The launch checks kleya's tags on the cluster, the log group and the role before it uses them.
> - **Task definition.** The launch registers it in the family `kleya-node-<arch>`, with kleya's tags. If the newest revision is equal in every field that kleya sets, it is used again. The plugin compares the fields themselves and not a digest in a tag, which anyone who may register a revision could copy. It has one container `node`, `initProcessEnabled`, a stop timeout of 120 seconds, and the log driver `awslogs` with the stream prefix `kleya`.
> - **Image.** `public.ecr.aws/amazonlinux/amazonlinux:2023`, unless `fargate.image` names another image based on Amazon Linux 2023. Nobody builds or hosts an image for kleya. The container's command is the [start script](../../05-bootstrap-rendering.md#containers), which installs the development environment of the EC2 bootstrap and the pinned binaries at every start. That takes about a minute for the packages, and the task is billed for it. With `fargate.image` the script leaves the development environment to that image and installs only what kleya needs.
> - **Run.** `RunTask` with the size, `ephemeralStorage` and public configuration as overrides, `launch_nonce` as `clientToken` and `startedBy`, a public address in a public subnet, and the zero-ingress `kleya-service` group. Any entry in `failures` is an error although the call succeeded.
> - **Size.** The vCPU and memory pairs that Fargate documents, from `0.25vcpu-0.5gb` to `32vcpu-244gb`. The default quota of a new account is 6 vCPU for each market, which one default Node of 4 vCPU nearly fills.
> - **Rights inside.** The container starts as root with the default capabilities of ECS. `sudo` works.
> - **Spot.** AWS sends `SIGTERM` two minutes before it takes the task. The supervisor stops the daemons, and the Node is gone. There is no fallback to on-demand.
> - **Spaces.** The `spaces` field of the backend is `none`. Fargate gives a container neither `CAP_SYS_ADMIN` nor `/dev/fuse`, so nothing can be mounted there. `kleya node copy` and Git remotes move files instead. `kleya launch --backend fargate --space …` exits `2` and names `--backend ec2`.
> - **Terminate.** `StopTask`. AWS shows the task as `STOPPED` for about an hour. `list` leaves it out.

### `nodes/specs/05-compute-provider-plugins.md` → MicroVM backend (Add)

> ## MicroVM backend
>
> - **Resources.** [Setup](#aws-resources) with `--backend microvm` creates:
>
>   | Resource | Name | Content |
>   |---|---|---|
>   | S3 bucket | `kleya-artifacts-<region>-<hash>` | The build archives. Same settings as the Space bucket, but without versions. Belongs to kleya alone, so teardown empties and deletes it |
>   | Build role | `kleya-microvm-build-<region>` | `s3:GetObject` on the archives, and streams and events in the log groups `/aws/lambda-microvms/kleya-node-*` |
>   | Execution role | `kleya-microvm-<region>` | No permission. A Node gets valid credentials of this role, with which AWS allows it nothing but `sts:GetCallerIdentity`. Made before the image, so that a launch never meets a role that is too new |
>   | Image | `kleya-node-<size>-<arch>` | One for each size in `microvm.sizes`, with kleya's tags |
>
> - **Who builds the image.** Lambda does, in the operator's account, from a zip with a `Dockerfile` and the [install script](../../05-bootstrap-rendering.md#containers). The container base is `public.ecr.aws/lambda/microvms:al2023-minimal`, whose OpenSSL is safe to snapshot. A build takes minutes, and setup waits for it with `pending` answers. Size, architecture and capabilities are fixed in the image.
> - **Which version.** The archive has the object key `images/<digest>.zip`. `<digest>` is the `BLAKE3` of the archive, which has fixed times and a fixed order of entries so that every host makes the same one, the size, the architecture, the hooks and the roles. AWS keeps the location of the archive in each image version, so a version shows what it was built from and no tag can disagree with it. A launch computes the digest and takes the newest version with that key that is `SUCCESSFUL` and `ACTIVE`. Without one it answers `config-invalid` and names the setup command, for example after `kleya update`. Operators with two versions of kleya can share an account in this way.
> - **Building.** Setup builds a version if none has the digest, or if the Lambda base image version of the newest one is no longer `AVAILABLE`. A build of the same digest that already runs is waited for. A failed one is a failed step, with the reason from AWS and the name of the build log, and the next setup builds again. Setup keeps the newest `MICROVM_IMAGE_VERSIONS_KEPT` (3) versions and deletes older ones from which no VM runs, and each archive that no version uses any more.
> - **Nothing unique in the snapshot.** Every VM of an image starts with the same memory and disk. While the image is built, only `kleya-enroll-aws identify` runs. No key, nonce or random value is made before `/run`, `/etc/machine-id` is emptied at the end of the installation, and every daemon starts after `/run`. Nothing asks AWS for credentials during the build: they would be those of the build role, and a request in flight can keep them beyond the snapshot.
> - **Run.** `RunMicrovm` with the ARN of the image, the version chosen above, the execution role, `launch_nonce` as `clientToken`, `HTTP_INGRESS`, `INTERNET_EGRESS`, runtime logging off, and the public configuration as `runHookPayload`. If AWS cannot assume the role, the call still succeeds and the VM is `TERMINATED` at once. `wait-running` then fails with the reason that `GetMicrovm` gives. A new launch has a new nonce.
> - **Not suspended.** AWS counts only traffic through its endpoint as activity, and a Node has none there. The idle policy therefore sets `maxIdleDurationSeconds` to 28,800, the longest life of a VM, `suspendedDurationSeconds` to 0 and `autoResumeEnabled` to false. kleya never suspends a Node.
> - **Rights inside.** AWS sets `NoNewPrivs` for every process, so `sudo` cannot work and the development user never becomes root. The supervisor starts as root and gives its rights up for each unit. System packages have to be in the image. The image asks for no additional capabilities.
> - **Network.** The managed connector lets no UDP out. Connections use the relays of `iroh` over HTTPS.
> - **Eight hours.** AWS ends the VM after `microvm.max_duration_seconds`, at most and by default 28,800, whatever runs on it. Its disk is lost. `kleya launch` and `kleya list` show when. Nothing extends it.
> - **Burst.** The size is the baseline. AWS lets the VM use up to four times that and bills what is used above it. Programs in the VM see the larger numbers.
> - **Spaces.** The `spaces` field of the backend is `none`. The kernel has no NFSv3 client. `--space` exits `2` as on Fargate.
> - **Terminate.** `TerminateMicrovm`.

### `nodes/specs/05-compute-provider-plugins.md` → Capacity and quota (Add)

> ## AWS capacity and quota errors
>
> | Code | EC2 | ECS | Lambda MicroVMs |
> |---|---|---|---|
> | `capacity` | `InsufficientInstanceCapacity`, `InsufficientFreeAddressesInSubnet`, `SpotMaxPriceTooLow` | A failure or stop reason that says `Capacity is unavailable at this time`, stop code `SpotInterruption` before `RUNNING` | `InsufficientCapacityException` |
> | `quota` | `VcpuLimitExceeded`, `InstanceLimitExceeded`, `MaxSpotInstanceCountExceeded` | A message that names the vCPU limit | `ServiceQuotaExceededException` |
>
> The message names the size, market, region and, on EC2, the zone, and what to change. A quota message has the code to ask an increase for: `L-1216C47A` for on-demand and `L-34B43A08` for spot instances of the families A, C, D, H, I, M, R, T and Z, `L-3032A538` for Fargate and `L-36FBB829` for Fargate Spot. Each other EC2 family has a quota of its own, and the message then names no code. The plugin does not try another zone, size or market by itself. After `SpotMaxPriceTooLow` the spot request can stay open, and the message has the command that finds it.

### `nodes/specs/05-compute-provider-plugins.md` → AWS resources (Modify)

The section comes from the [setup change](2026-12-26-aws_resource_setup.md) and is not on the canonical page yet. Current text there:

> Other backends add components of their own.

New text:

> The [Fargate](#fargate-backend) and [MicroVM](#microvm-backend) backends add the components that their sections name.

Added after "Permissions of the operator":

> The trust policies name `ecs-tasks.amazonaws.com` for the Fargate role and `lambda.amazonaws.com` for the two MicroVM roles, and require `aws:SourceAccount`. Those of the MicroVM roles also require that `aws:SourceArn` matches `arn:<partition>:lambda:<region>:<account>:microvm-image:kleya-node-*`. `iam:PassRole` is limited to the one role and service.
>
> The policies limit ECS actions to the cluster `kleya` by resource or `ecs:cluster`, task definitions to the family `kleya-node-*`, logs to the groups named above, and MicroVM actions to the images `kleya-node-*`. `ecs:DescribeTaskDefinition`, `lambda:ListMicrovms`, `lambda:ListMicrovmImages`, `lambda:ListManagedMicrovmImages`, `lambda:PassNetworkConnector` and `lambda:CreateMicrovmImage` know no resource and stand alone.
>
> | Backend | Further actions to launch, list and terminate | Further actions to set up and tear down |
> |---|---|---|
> | `ec2` | `ec2:DescribeSpotInstanceRequests`, which knows no resource, and `ec2:CancelSpotInstanceRequests` on requests with kleya's tag | — |
> | `fargate` | The `ec2:Describe*` and security group actions of `ec2`, `ecs:RunTask`, `ecs:StopTask`, `ecs:ListTasks`, `ecs:DescribeTasks`, `ecs:DescribeClusters`, `ecs:RegisterTaskDefinition`, `ecs:DescribeTaskDefinition`, `ecs:TagResource`, `iam:GetRole`, `iam:PassRole`, `logs:DescribeLogGroups`, `logs:ListTagsForResource`, `logs:GetLogEvents` | `ecs:CreateCluster`, `ecs:PutClusterCapacityProviders`, `ecs:DeleteCluster`, `ecs:ListTaskDefinitions`, `ecs:DeregisterTaskDefinition`, `ecs:DeleteTaskDefinitions`, `logs:CreateLogGroup`, `logs:PutRetentionPolicy`, `logs:TagResource`, `logs:DescribeLogGroups`, `logs:DeleteLogGroup`, `iam:CreateServiceLinkedRole` for ECS |
> | `microvm` | `lambda:RunMicrovm`, `lambda:GetMicrovm`, `lambda:ListMicrovms`, `lambda:TerminateMicrovm`, `lambda:CreateMicrovmAuthToken`, `lambda:PassNetworkConnector`, `lambda:GetMicrovmImage`, `lambda:GetMicrovmImageVersion`, `lambda:ListMicrovmImages`, `lambda:ListMicrovmImageVersions`, `lambda:ListTags`, `iam:GetRole`, `iam:PassRole` | `lambda:CreateMicrovmImage`, `lambda:UpdateMicrovmImage`, `lambda:DeleteMicrovmImage`, `lambda:DeleteMicrovmImageVersion`, `lambda:ListManagedMicrovmImages`, `lambda:ListManagedMicrovmImageVersions`, `lambda:TagResource`, `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` on the artifact bucket, `logs:DescribeLogGroups`, `logs:DeleteLogGroup` for the build logs |
>
> Everyone with the launch policy of a backend can start any program under the roles of that backend. For Fargate this includes writing to the log streams of other tasks, because the role can be passed as a task role too. Operators who launch in one account therefore trust each other, as they do with `secret`, where each of them may terminate or replace the others' Nodes.

### `nodes/specs/05-compute-provider-plugins.md` → Decisions (Add)

> - *Backends inside one provider.* **`--backend` on `aws`, not providers `aws-fargate` and `aws-microvm`.** They share the account, the configuration, the setup and the list. Three plugins would show three lists and triple the release binaries.
> - *`--instance-type` names the size on every backend.* **No second flag.** The value has the form that the backend uses, and a wrong form is refused with examples.
> - *No image of our own for Fargate.* **Install at start.** A published image would need a registry account, a build for each release and architecture, and trust in one more channel. A private one needs a builder in the operator's account, which Fargate does not have.
> - *One MicroVM image for each size.* **Lambda fixes the size when it builds.** The default is the largest size, because it has the most disk.
> - *No VPC connector.* **MicroVMs use the internet egress of AWS.** A connector needs subnets, a role, addresses that cost money while idle and about ten minutes to create. Relays over HTTPS work without one. A connector gives UDP behind a symmetric NAT, which rarely leads to a direct path.
> - *No Spaces without a mount yet.* **`none` until local copies exist.** The field already has the value `copy` for them.
> - *No prices in the program.* **`kleya` shows what is billed, not what it costs.** `--dry-run` prints size, market, disk and end time. Prices differ by region and change, and a wrong figure is worse than none. `docs/nodes.md` has a dated table and links to the price lists.

### `nodes/specs/00-overview.md` → Goals (Modify)

Current text:

> 4. Support heterogeneous compute targets (`aws-ec2`, `bare-metal`, `macos`, `container`) via

New text:

> 4. Support heterogeneous compute targets (`aws-ec2`, `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, `container`) via

### `nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Modify)

Current text:

> (default on `bare-metal`, `macos`, and `container` Nodes).

New text:

> (default on `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, and `container` Nodes). On the two AWS kinds the daemons start only after the installation has succeeded, and no SSH server is installed.

### `core/specs/00-overview.md` → Scope summary (Modify)

Current text:

> Invokes `/opt/kleya/bin/kleya-enroll-<provider>` once on first boot if `--enrollment secret` |

New text:

> Invokes `/opt/kleya/bin/kleya-enroll-<provider>` once on first boot if `--enrollment secret`. With `attested`, the start script and the supervisor run it instead, and `kleyad` does not |

### `core/specs/01-identity-and-enrollment.md` → Attested fingerprints (Add)

A new section after "One-shot workload enrollment helper":

> ## Attested fingerprints
>
> On a machine without a workload identity that a key service can check, the compute provider vouches for the fingerprint instead. The handshake is the one of [fingerprint enrollment](#post-quantum-kleyacore1-handshake), unchanged. Only the way in which the controller learns the fingerprint differs: a program reads it, and not a person. In `HostBinding` the enrollment is `fingerprint`.
>
> 1. `kleya launch` starts the Node with public values only: name, scope, controller `EndpointId`, `launch_nonce` and capabilities.
> 2. `kleya-enroll-aws identify` learns which task or VM it runs in and writes `binding.json` and the daemon configuration. `kleyad` starts and creates its identity.
> 3. `kleya-enroll-aws attest` publishes a `NodeAttestation`: `host_id`, `nonce` and fingerprint.
> 4. The plugin's `attest` reads it from the channel of exactly the Node that it launched, and checks `host_id` and `nonce`.
> 5. `kleya` passes the fingerprint to `kleyad`, which completes the handshake only with the holder of those keys.
>
> | Backend | Identity (step 2) | Channel (steps 3 and 4) | Why it belongs to this Node |
> |---|---|---|---|
> | `aws-fargate` | Task metadata endpoint | First valid line of the log stream `kleya/node/<task-id>` | ECS names the stream after the task. Containers cannot choose it and cannot get the credentials of the execution role that writes it |
> | `aws-microvm` | `microvmId` in the `/run` hook | `GET /kleya/attestation` on port `MICROVM_ATTEST_PORT` (8476), through the HTTPS endpoint of the VM | AWS routes the endpoint, and the token is valid for this VM and this port only |
>
> The plugin accepts an endpoint only if its host ends in `.lambda-microvm.<region>.on.aws`, over TLS with public roots, and follows no redirect. The certificate is the same for all VMs. The host name and the token select this one.
>
> **What this proves, and to whom.** The controller learns that AWS delivered the fingerprint from the task or VM that its own credentials started. The handshake after it is bound to that fingerprint: the Node has to prove that it holds both private keys behind it, and its `Hello` has to carry the `host_id` and `nonce` of this launch. An answer from another Node therefore fails, even if it copied a genuine attestation. The controller does not trust the network, other Nodes, or other tasks. It does trust AWS, as `secret` does.
>
> **Who could answer in place of the Node.**
>
> | Who | Can it name another fingerprint? |
> |---|---|
> | Another Node, also a hostile one | No. A Fargate task has no credentials, a MicroVM has some without permissions, and neither can reach the channel of another |
> | A package or image that runs before the attestation | Yes, but it has root on the Node by then and could as well take the real keys. The same holds on EC2. The base images, the package sources and `fargate.image` are trusted |
> | A program that the operator starts later | No. The first valid line counts, the plugin reads once, and no program of the operator runs before pairing |
> | Someone who may launch in the account | On Fargate yes, because the policy to launch lets them write to the log group through a task of their own. See [permissions](../../nodes/specs/05-compute-provider-plugins.md#permissions-of-the-operator) |
> | An administrator of the account | Yes, as with `secret`, where they can change the key policy |
>
> Nothing in the exchange is secret, so nothing can leak from the task definition, the overrides, the log or the run payload. Unlike `secret`, it needs no key and no rights for the Node.
>
> **If it does not succeed.** Lines that do not parse, are too long, or carry another `host_id` or `nonce` are skipped. After `ATTEST_SECONDS_MAX` (900) `attest` answers `timeout`, and `kleya launch` exits with `NodeWaitTimeout` (6). If the Node ends first, it answers `provider` with the reason from AWS, which is exit `70`. A Node that still runs goes on running and costing money, and the message names it. `kleya node enroll HANDLE` tries again while the Node publishes, which is 900 seconds from its start. After that, only `kleya terminate` and a new launch help.
>
> **On a MicroVM the endpoint stays open.** AWS has no way to change it while the VM runs. Whoever may call `lambda:CreateMicrovmAuthToken` for the image can reach every port on which a program in the VM listens, **also one that is bound to `127.0.0.1`**. To the program the request seems to come from `127.0.0.1`. A development server, a debugger or a database without a password is therefore open to everyone with that right, and to nobody else. The daemons of kleya listen on Unix sockets and authenticated `iroh` connections only. The program behind the hooks and the one on port 8476 end when they are no longer needed. `docs/nodes.md` and the skill tell operators and agents to use a Unix socket or a password for servers on a MicroVM.

### `core/specs/01-identity-and-enrollment.md` → One-shot workload enrollment helper (`enroll-provider/v1`) (Modify)

Current text:

> Run with the single argument `--version` it prints its name and version and exits without reading stdin.

New text:

> Run with the single argument `--version` it prints its name and version and exits without reading stdin. On Fargate and MicroVM Nodes the same binary has two other commands, which use neither the SDK nor credentials:
>   - `kleya-enroll-aws identify --backend fargate|microvm` runs once as root before the daemons. On Fargate it reads `${ECS_CONTAINER_METADATA_URI_V4}/task`. On a MicroVM it listens on `MICROVM_HOOK_PORT` (9000), answers `/ready` with 200, waits for `/run`, takes the MicroVM ID from its body, writes the files and a new `/etc/machine-id`, answers 200 and exits. It accepts one `/run`. A body that is too large, does not parse or lacks a field gets 400 and ends the command with a failure, so the Node never starts. AWS lets no request through the endpoint before `/run` has succeeded.
>   - `kleya-enroll-aws attest --backend fargate|microvm` runs as the development user once `kleyad` has an identity. On Fargate it prints the line every `ATTEST_REPEAT_SECONDS` (10), because the log driver may drop lines. On a MicroVM it serves it. It exits when `binding.json` is `paired`, or after `ATTEST_SECONDS_MAX` (900).

### `core/specs/01-identity-and-enrollment.md` → Assumptions and open questions (Modify)

Current text:

> carrying `node_kind` (`NodeKind`: `aws-ec2`, `bare-metal`, `macos`, `container`)

New text:

> carrying `node_kind` (`NodeKind`: `aws-ec2`, `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, `container`)

A new Decision:

> - *Attest the fingerprint; do not seal a secret.* **Fargate and MicroVMs use a public value on a channel that AWS ties to the workload.** KMS has no condition key for a task or a MicroVM. With one role for all Nodes, any of them could open an envelope meant for another. A policy on `aws:userid` worked in a test, but would rest on session names that AWS does not document and cuts short for a MicroVM, and a role for each launch would give everyone who launches the right to create roles.

### `core/specs/04-supervision-and-updates.md` → Independent unit topology (Modify)

Current text:

> On Linux Nodes, each component runs as its own unprivileged systemd unit

New text:

> On Linux Nodes with systemd, each component runs as its own unprivileged systemd unit

### `core/specs/04-supervision-and-updates.md` → Supervision without systemd (Add)

A new section after "Independent unit topology":

> ## Supervision without systemd
>
> A container has no systemd. There `kleyad supervise --config /etc/kleya/supervise.json` runs the units:
>
> - **Rights.** It starts as root from a copy of `kleyad` at `/usr/local/libexec/kleya/kleyad`, which belongs to root. The binaries in `/opt/kleya/bin` belong to the development user, because `kleyad` replaces them, so root must never run one. An update pushed to the Node does not change the copy. A new launch does. The supervisor refuses to start if its own program, the configuration or a directory above one of them can be changed by anyone but root. It runs every unit and hook as the one account that the configuration names as `user`, which is never root, without supplementary groups. Without root it can only run units as its own account. `no-new-privileges` does not disturb it.
> - **Environment.** A unit gets `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH` and what its `environment` sets, and nothing of the environment of the container. The supervisor makes the runtime directory `/run/kleya` for the account, as `RuntimeDirectory` does.
> - **Units.** They start in the order of the configuration: `kleyad`, `kleya-spaced`, `kleya-noded`, and `kleya-attest`, which ends with status 0 after pairing. A unit with the argument `%i` is a template, as `kleya-spaced` is. It starts only on request, once for each instance that a request names, with the name in place of `%i`. After a restart of the container `kleyad` starts the daemon of each Space with a local store, as on EC2. A supervisor accepts at most `SUPERVISE_INSTANCES_MAX` (64) different instances in its life.
> - **Restarts.** A unit with `restart: on-failure` that ends in any way but with status 0 starts again after `SUPERVISE_RESTART_SECONDS` (5), for as long as the container runs. An end by a signal is a failure, also by `SIGTERM`. `pre_start` runs before each start, and must succeed. `post_stop` runs after a unit has ended by itself, and if it fails, the unit has failed. It does not run after a requested restart or at the end of the container. Each has `SUPERVISE_HOOK_SECONDS_MAX` (10). For `kleyad` they are `kleyad-restore` and `kleyad-unconfirmed`, so updates, probation and rollback work as on EC2.
> - **Requests.** It listens on `/run/kleya-supervise/supervise.sock`. The socket has mode `0600` and belongs to the account. Its directory has mode `0755` and belongs to root, so the account cannot put another socket or a link in its place. `kleyad serve --system-node --supervisor` restarts units and asks for their state there, instead of through `sudo systemctl`. Each connection carries one `SuperviseRequest` and one `SuperviseReply`, each a line of JSON of at most `SUPERVISE_LINE_BYTES_MAX` (1,024) bytes. A line that is longer, late by `SUPERVISE_IO_SECONDS` (5) or not valid closes the connection. A request names a unit of the configuration and may name an instance. It never carries a command, a path or an account. A program of the development user can therefore restart daemons, as it can on EC2, and nothing more. `restart` answers when the unit runs again or could not be started.
> - **Capabilities.** `EnableCapability` for `nodes` succeeds, because every unit starts with the host. For `spaces` it is as on EC2. `DisableCapability` is refused with `io`.
> - **Output.** What a unit prints goes to `/var/log/kleya/<unit>.log`, or `<unit>@<instance>.log`, with one older file beside it, each of at most `SUPERVISE_LOG_BYTES_MAX` (10 MiB) and mode `0640`. If the disk is full, the unit goes on, and the log says later how many bytes are missing. Only a unit with `output: inherit` writes to the output of the container. That is `kleya-attest` on Fargate, so no log of a daemon reaches CloudWatch. The supervisor itself writes there which unit has started, failed or stopped, with the path of its log. It reports failures in a row only at each power of two, and says when the unit has then run for `SUPERVISE_STEADY_SECONDS` (60).
> - **End.** On `SIGTERM`, `SIGINT`, `SIGQUIT` or `SIGHUP` it stops the units in the opposite order: `kleya-attest`, `kleya-noded`, all Spaces together, and `kleyad`. So no program writes during the last flush of a Space, and the connection to the peers outlives it. Each unit gets `SIGTERM`, and after its `stop_seconds` its whole process group gets `SIGKILL`. These are 0, 10, `SPACE_STOP_TIMEOUT_SECONDS` (90) and 10 seconds. The sum may not exceed `SUPERVISE_STOP_SECONDS_MAX` (110), or the configuration is refused. ECS waits 120 seconds. Docker waits 10 by default, so a Space needs `docker stop -t 120`. A MicroVM ends without a signal.
> - **Process 1.** If it is process 1, it runs itself as a child, passes signals on to it and collects the exit status of every orphaned process. The container ends with the status of the child.
> - **Pause.** A container may be paused for hours. The time of a pause counts for at most one second towards the time that a unit has to stop. A `kleyad` on probation is rolled back after a pause that is longer than its probation, because its controller did not reach it.
>
> Two things that systemd does are missing. A unit has no memory limit of its own, and processes that a killed `kleya-noded` leaves behind go on until they end or the Node does. The files under `/var/log/kleya` are the only log of the daemons. A Node whose `kleyad` never comes up cannot be asked for them.

### `core/specs/04-supervision-and-updates.md` → Decisions (Add)

> - *A supervisor in `kleyad`.* **No systemd in the container, and no further binary.** systemd needs cgroup and mount rights that Fargate does not give. It does run on a MicroVM, but only with all capabilities, and one way for both backends is less to build and to test. A shell loop could not answer requests or keep the rollback rules. `kleyad` is on every Node already, and the code has no cloud SDK.
> - *One account for all units.* **`user` belongs to the configuration and not to each unit.** The socket belongs to one account too, and no unit needs another.
> - *The directory of the socket belongs to root.* **The account can use the socket and not replace it.** In a directory of the account, root would change the owner of a path that the account can turn into a link.
> - *No action to stop a unit.* **A request asks for the state or a restart.** `kleyad` never stops a unit through systemd without a right of its own either. The daemon of a Space ends when the Space is unmounted.
> - *`kleya-attest` gets no time to stop.* **It has nothing to store.** The time goes to the Spaces, which need 90 of the 110 seconds.

### `cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> 2. Calls `EnrollmentPreflight` (when `--enrollment secret`) and `Launch` + `WaitRunning` on `kleya-node-<p>`,

New text:

> 2. Calls `DescribeProvider`, `EnrollmentPreflight` and `Launch` + `WaitRunning` on `kleya-node-<p>`, and `Attest` when the preflight answers `attested`,

### `02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya launch [--provider NAME] [--name NAME] [--instance-type TYPE] [--market spot|on-demand]
>              [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap] [--enrollment secret|fingerprint]
> ```

New text:

> ```text
> kleya launch [--provider NAME] [--backend NAME] [--name NAME] [--instance-type TYPE] [--disk GIB]
>              [--market spot|on-demand] [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap]
>              [--enrollment secret|fingerprint|attested]
> ```

### `02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` (Modify)

Current text:

> `--enrollment` defaults to `secret`; `--enrollment fingerprint` avoids cloud secret delivery setup.

New text:

> `--enrollment` defaults to the first mode of the backend: `secret` on EC2, `attested` on Fargate and MicroVMs. `--enrollment fingerprint` avoids cloud secret delivery setup, and needs a backend on which the operator can read the fingerprint.

Current text:

> - `kleya list [--provider NAME] [--json]` lists managed `ProviderNode` records from the selected compute plugin.

New text:

> - `kleya list [--provider NAME] [--json]` lists managed `ProviderNode` records of all backends from the selected compute plugin: ID, name, state, backend, size, market, scope, start and, if the provider ends the Node by itself, its end. A Node without a name at the provider gets the one of its local `HostBinding`.

### `03-configuration.md` → Canonical schema (Modify)

Current text:

> ```toml
> install_ghostty_terminfo = true
> ```

New text:

> ```toml
> install_ghostty_terminfo = true
> backend = "ec2"              # ec2 | fargate | microvm
> disk_gib = 100               # ec2: 8-16384, fargate: 21-200, not used by microvm
>
> [providers.aws.fargate]
> size = "4vcpu-16gb"
> architecture = "arm64"
> # image = "public.ecr.aws/amazonlinux/amazonlinux:2023"
>
> [providers.aws.microvm]
> sizes = ["8gb"]              # images that setup builds; launch uses the first by default
> architecture = "arm64"
> max_duration_seconds = 28800
> ```

### `05-bootstrap-rendering.md` → Containers (Add)

A new section after "Template body":

> ## Containers
>
> A Node in a container uses the same assets without systemd, `cloud-init` or the SSH units. [`container.rs`](../../crates/kleya-node-aws/src/container.rs) renders two scripts for Amazon Linux 2023.
>
> - **Install**, once and as root: the packages, after `microdnf swap -y microdnf-dnf dnf` where only `microdnf` exists, the account `ec2-user` with the `sudo` rights of the EC2 image, the [development environment](#template-body) unless `fargate.image` is set, the pinned binaries, `kleyad-restore`, `kleyad-unconfirmed`, `noded.json` and `supervise.json`. It fetches the binaries over HTTPS and compares their SHA-256 digests. An `s3://` address is refused, because a container has no credentials at that time. `kleyad` and `kleya-enroll-aws` are also, or only, in `/usr/local/libexec/kleya`, which belongs to root, because root runs them. The script empties `/etc/machine-id`.
> - **Start**, at each start of the container: `kleya-enroll-aws identify`, then `exec kleyad supervise`, which [runs the daemons](../core/specs/04-supervision-and-updates.md#supervision-without-systemd).
>
> On Fargate the container's command runs both. A failed installation ends the container, so the task stops with that status and never enrolls. On a MicroVM the `Dockerfile` runs the first, and the second is the `ENTRYPOINT`.
>
> The Fargate command is limited to `FARGATE_SCRIPT_BYTES_MAX` (49,152), because a task definition may have 64 KiB in all. The start script holds nothing about a single launch: that arrives as a `WorkloadConfig`, in the environment variable `KLEYA_NODE_CONFIG` on Fargate and as the run payload on a MicroVM, with at most `WORKLOAD_CONFIG_BYTES_MAX` (4,096) bytes. All of it is public.

### `06-launch-and-connect.md` → Zero-config defaults (Modify)

Current text:

> for `kleya-node-aws`: `eu-west-1`, `m8g.xlarge`, `spot` / `one-time`, `amazon-linux-2023-arm64`, zero-ingress `kleya-service` SG, encrypted root EBS volume)

New text:

> for `kleya-node-aws`: `eu-west-1`, backend `ec2`, `m8g.xlarge`, `spot` / `one-time`, `amazon-linux-2023-arm64`, zero-ingress `kleya-service` SG, encrypted root EBS volume of 100 GiB; `4vcpu-16gb` on Fargate and `8gb` for a MicroVM)

### `06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Current text:

> On a real launch, `kleya` verifies enrollment preflight (for `--enrollment secret`), generates a 32-byte random `launch_nonce`,

New text:

> On a real launch, `kleya` verifies enrollment preflight, generates a 32-byte random `launch_nonce`,

Added at the end of that paragraph:

> With `attested`, `kleya` then asks the plugin for the fingerprint, within the readiness budget, and enrolls with it. `--no-wait-bootstrap` still waits for that, because the Node publishes it only for a limited time. If the wait is interrupted, `kleya node enroll HANDLE` without `--fingerprint` asks again while the Node still publishes it. It does so only for a binding that is still pending.

### `07-error-model.md` → Exit-code mapping (Modify)

Current text:

> | 70 | `Adapter`, `PluginFailed` | Compute or auth provider plugin returned a provider error |

New text:

> | 70 | `Adapter`, `PluginFailed` | Compute or auth provider plugin returned a provider error |
> | 71 | `CapacityUnavailable` | The provider has no capacity for this size, market and place now. Nothing was started |
> | 72 | `QuotaExceeded` | A quota of the account is reached. Nothing was started, and repeating does not help |

### `07-error-model.md` → Decisions (Add)

> - *Separate codes for capacity and quota.* **`71` and `72`, not `70`.** A script can try another size, market or region after the first, and must not after the second.

### `08-testing.md` → Regression coverage (Add)

> - Exercise each AWS backend through `node-provider/v1` against a fake that rejects unexpected calls: launch, a lost reply, `failures` in a successful `RunTask`, every state of the table, a MicroVM that ends because its role cannot be assumed, a replayed token of a MicroVM that has ended, capacity and quota errors, `list` with one backend denied, and terminate. Check that a value which a backend does not take is refused.
> - Exercise attested enrollment with real daemons: `identify` and `attest` against a local metadata server and a local hook client, then a handshake over loopback. Refuse an attestation with another `host_id` or `nonce`, a second `/run`, and a Node whose keys do not match the fingerprint.
> - Exercise `kleyad supervise` with real programs: order of start and end, restart after a crash, a `kleyad` update that is confirmed and one that is rolled back, a capability that is rolled back, a unit that ignores `SIGTERM`, instances of a template, a configuration that others can write, a request for an unknown unit, a line that is too long or late, a full log, and stop times that add up to 110 and 111 seconds. In a container without systemd also: orphaned processes as process 1, the account and capabilities of each unit, that the account can change nothing that root runs or trusts, nothing of a daemon or of the environment in the log of the container, pairing and a program over loopback, `no-new-privileges`, a full disk, a pause, and a Space that takes 12 seconds to store its last edits.

### `00-overview.md` → Non-goals (Modify)

Current text:

> - Cost reporting.

New text:

> - Cost reporting. `kleya launch --dry-run` and `kleya list` show size, market, disk and end time, not prices.
> - Amazon ECS Managed Instances. They can give a container the right to mount, but they are instances that AWS runs in the operator's account, with their own capacity provider and life cycle. For that case EC2 Nodes are simpler and already work.

### `architecture-principles.md` → Workspace layout (Modify)

Current text:

> optional `kleya-enroll-aws` (on AWS EC2 `--enrollment secret` Nodes only)

New text:

> optional `kleya-enroll-aws` (on AWS Nodes with `--enrollment secret` or `attested`)

### `architecture-principles.md` → Runtime model (Modify)

Current text:

> remote Nodes (run as `kleyad.service` under systemd)

New text:

> remote Nodes (run as `kleyad.service` under systemd, or by `kleyad supervise` where there is no systemd)

### `architecture-principles.md` → Split AWS crates (`kleya-auth-aws`, `kleya-node-aws`, `kleya-enroll-aws`) (Modify)

Current text:

> installed on AWS EC2 `--enrollment secret` Nodes only).

New text:

> installed on AWS Nodes with `--enrollment secret` or `attested` only. On the latter it uses neither the SDK nor credentials).

### `architecture-principles.md` → Dependency graph (Modify)

Current text:

> `kleya-enroll-aws` isolates remote EC2 IMDSv2 + KMS decryption as a tiny `enroll-provider/v1` helper.

New text:

> `kleya-enroll-aws` isolates remote EC2 IMDSv2 + KMS decryption as a tiny `enroll-provider/v1` helper, and what a Fargate task or MicroVM must know about AWS to name and attest itself. `kleyad supervise` knows nothing about AWS.

---

## Type changes

`NodeKind` in `core/specs/canonical-types.schema.json` becomes the enum below. `ExitCode` in the global schema gains 71 and 72. The other definitions go to `nodes/specs/canonical-types.schema.json`, where `ProviderNode`, `NodeProviderInfo` and `NodeLaunchSpec` are replaced and the rest is new. `PreflightRequest`, `PreflightResponse` and `NodesResponse` replace the members of that `kind`; `AttestRequest` and `AttestedResponse` are added.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "NodeKind": {
      "type": "string",
      "enum": ["aws-ec2", "aws-fargate", "aws-microvm", "bare-metal", "macos", "container"]
    },
    "BackendName": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$" },
    "EnrollmentMode": { "enum": ["secret", "fingerprint", "attested"] },
    "NodeBackendInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "node_kind", "enrollment_modes", "markets", "spaces"],
      "properties": {
        "name": { "$ref": "#/$defs/BackendName" },
        "node_kind": { "$ref": "https://kleya.dev/schemas/core-canonical-types.schema.json#/$defs/NodeKind" },
        "enrollment_modes": {
          "type": "array",
          "minItems": 1,
          "uniqueItems": true,
          "description": "The first is the default.",
          "items": { "$ref": "#/$defs/EnrollmentMode" }
        },
        "markets": { "type": "array", "uniqueItems": true, "items": { "enum": ["spot", "on-demand"] } },
        "spaces": { "enum": ["mount", "copy", "none"] }
      }
    },
    "NodeProviderInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "protocol", "version", "backends"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "protocol": { "const": "node-provider/v1" },
        "version": { "type": "string", "minLength": 1, "maxLength": 64 },
        "backends": { "type": "array", "minItems": 1, "maxItems": 8, "items": { "$ref": "#/$defs/NodeBackendInfo" } }
      }
    },
    "ProviderNode": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "scope", "node_id", "backend", "node_kind", "state", "managed"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "scope": { "type": "string", "minLength": 1 },
        "node_id": { "$ref": "#/$defs/ProviderNodeId" },
        "name": { "type": ["string", "null"], "minLength": 1, "maxLength": 63 },
        "backend": { "$ref": "#/$defs/BackendName" },
        "node_kind": { "$ref": "https://kleya.dev/schemas/core-canonical-types.schema.json#/$defs/NodeKind" },
        "state": { "$ref": "#/$defs/ProviderNodeState" },
        "managed": { "type": "boolean" },
        "instance_type": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "market": { "enum": ["spot", "on-demand", null] },
        "started_at": { "type": ["string", "null"], "format": "date-time" },
        "expires_at": { "type": ["string", "null"], "format": "date-time" },
        "summary": { "type": ["string", "null"] }
      }
    },
    "NodeLaunchSpec": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "launch_nonce", "controller", "enrollment", "enabled_capabilities", "release_artifacts", "dry_run", "provider_config"],
      "properties": {
        "name": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" },
        "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "backend": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BackendName" }] },
        "enrollment": { "$ref": "#/$defs/EnrollmentMode" },
        "delivery_key": { "type": ["string", "null"], "minLength": 1 },
        "instance_type": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "market": { "enum": ["spot", "on-demand", null] },
        "disk_gib": { "type": ["integer", "null"], "minimum": 1, "maximum": 65536 },
        "enabled_capabilities": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" }
        },
        "release_artifacts": {
          "type": "array",
          "maxItems": 16,
          "description": "Each binary at most once for a target. Empty for a development build, which needs artifacts in provider_config, and if provider_config has artifacts for both architectures.",
          "items": { "$ref": "#/$defs/ReleaseArtifact" }
        },
        "dry_run": { "type": "boolean" },
        "provider_config": { "type": "object" }
      }
    },
    "PreflightRequest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "protocol", "kind", "provider_config"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "protocol": { "const": "node-provider/v1" },
        "kind": { "const": "enrollment-preflight" },
        "backend": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BackendName" }] },
        "enrollment": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/EnrollmentMode" }] },
        "provider_config": { "type": "object" }
      }
    },
    "PreflightResponse": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "kind", "scope", "backend", "enrollment"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "kind": { "const": "preflight" },
        "scope": { "type": "string", "minLength": 1 },
        "backend": { "$ref": "#/$defs/BackendName" },
        "enrollment": { "$ref": "#/$defs/EnrollmentMode" },
        "delivery_key": { "type": "string", "minLength": 1 }
      },
      "if": { "properties": { "enrollment": { "const": "secret" } } },
      "then": { "required": ["delivery_key"] },
      "else": { "not": { "required": ["delivery_key"] } }
    },
    "NodesResponse": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "kind", "nodes", "unread"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "kind": { "const": "nodes" },
        "nodes": { "type": "array", "items": { "$ref": "#/$defs/ProviderNode" } },
        "unread": {
          "type": "array",
          "maxItems": 8,
          "description": "Backends to which access was denied.",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["backend", "reason"],
            "properties": {
              "backend": { "$ref": "#/$defs/BackendName" },
              "reason": { "type": "string", "minLength": 1, "maxLength": 512 }
            }
          }
        }
      }
    },
    "AttestRequest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "protocol", "kind", "node_id", "launch_nonce", "timeout_seconds", "provider_config"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "protocol": { "const": "node-provider/v1" },
        "kind": { "const": "attest" },
        "node_id": { "$ref": "#/$defs/ProviderNodeId" },
        "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 900 },
        "provider_config": { "type": "object" }
      }
    },
    "AttestedResponse": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "kind", "fingerprint"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "kind": { "const": "attested" },
        "fingerprint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "WorkloadConfig": {
      "description": "Public launch values for a Node without user data.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "name", "scope", "controller", "nonce", "enabled_capabilities"],
      "properties": {
        "version": { "const": 1 },
        "name": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" },
        "scope": { "type": "string", "minLength": 1, "maxLength": 128 },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "enabled_capabilities": {
          "type": "array",
          "maxItems": 16,
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" }
        }
      }
    },
    "NodeAttestation": {
      "description": "One JSON line. In a log it follows the word kleya-attestation and a space.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "host_id", "nonce", "fingerprint"],
      "properties": {
        "version": { "const": 1 },
        "host_id": { "$ref": "#/$defs/ProviderNodeId" },
        "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "fingerprint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "SuperviseUnitName": { "type": "string", "pattern": "^kleya[a-z0-9-]{0,31}$" },
    "SuperviseRequest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "action", "unit"],
      "properties": {
        "version": { "const": 1 },
        "action": { "enum": ["state", "restart"] },
        "unit": { "$ref": "#/$defs/SuperviseUnitName" },
        "instance": {
          "type": "string",
          "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$",
          "description": "Required for a template, and refused for another unit."
        }
      }
    },
    "SuperviseReply": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "state"],
      "properties": {
        "version": { "const": 1 },
        "state": {
          "enum": ["running", "waiting", "stopped", "unknown-unit", "failed"],
          "description": "waiting: started again after a failure. failed: a restart did not succeed."
        }
      }
    },
    "SuperviseUnit": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "argv", "restart", "stop_seconds", "output"],
      "properties": {
        "name": { "$ref": "#/$defs/SuperviseUnitName" },
        "argv": {
          "type": "array",
          "minItems": 1,
          "maxItems": 32,
          "prefixItems": [{"type": "string", "pattern": "^/", "maxLength": 4096}],
          "items": { "type": "string", "maxLength": 4096 },
          "description": "With the argument %i the unit is a template."
        },
        "environment": {
          "type": "object",
          "maxProperties": 16,
          "propertyNames": { "pattern": "^[A-Z_][A-Z0-9_]{0,63}$" },
          "additionalProperties": { "type": "string", "maxLength": 4096 },
          "description": "Holds no secret."
        },
        "restart": { "enum": ["on-failure", "never"] },
        "stop_seconds": {
          "type": "integer",
          "minimum": 0,
          "maximum": 90,
          "description": "0: SIGKILL at once. The sum of all units is at most 110."
        },
        "output": { "enum": ["log", "inherit"] },
        "pre_start": { "type": "string", "pattern": "^/", "maxLength": 4096 },
        "post_stop": { "type": "string", "pattern": "^/", "maxLength": 4096 }
      }
    },
    "SuperviseConfig": {
      "description": "/etc/kleya/supervise.json, of at most 65,536 bytes",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "user", "units"],
      "properties": {
        "version": { "const": 1 },
        "user": {
          "type": "string",
          "pattern": "^[a-z_][a-z0-9_-]{0,31}$",
          "description": "Runs every unit. Its user ID is not 0."
        },
        "units": {
          "type": "array",
          "minItems": 1,
          "maxItems": 16,
          "description": "Started in this order.",
          "items": { "$ref": "#/$defs/SuperviseUnit" }
        }
      }
    }
  }
}
```

The provider error codes gain `capacity` and `quota`. `HostBinding` keeps its shape and gets only the longer `NodeKind`.

---

## Implementation notes

**Limits.** `node-core` owns those that both ends of a protocol need, `kleya-node-aws` those of AWS, and `kleya-core` those of the supervisor, because `kleya-ipc` checks its configuration and `kleya-node-aws` writes it.

| Constant | Value | Reason |
|---|---|---|
| `DISK_GIB_DEFAULT` | 100 | Holds a Rust workspace with its build output |
| `EC2_DISK_GIB_MIN` / `MAX` | 8 / 16,384 | Size of the AMI; gp3 without further settings |
| `FARGATE_DISK_GIB_MIN` / `MAX` | 21 / 200 | API |
| `FARGATE_SCRIPT_BYTES_MAX` | 49,152 | Leaves 16 KiB of the task definition for the rest |
| `FARGATE_LOG_RETENTION_DAYS` | 7 | Enough to look into a failed start |
| `WORKLOAD_CONFIG_BYTES_MAX` | 4,096 | Run payload of a MicroVM; also within the 8,192 characters of task overrides |
| `MICROVM_DURATION_SECONDS_MAX` | 28,800 | API |
| `MICROVM_IMAGE_VERSIONS_KEPT` | 3 | An image may have 50 versions |
| `MICROVM_HOOK_PORT`, `MICROVM_ATTEST_PORT` | 9000, 8476 | Separate, so that a token for one does not reach the other |
| `MICROVM_READY_SECONDS`, `MICROVM_RUN_SECONDS` | 600, 60 | Hook timeouts in the image |
| `MICROVM_TOKEN_MINUTES` | 15 | Covers `ATTEST_SECONDS_MAX` |
| `MICROVM_LIST_PAGE` | 50 | Largest page |
| `ATTEST_SECONDS_MAX`, `ATTEST_REPEAT_SECONDS` | 900, 10 | Readiness budget; at most 90 lines |
| `ATTESTATION_BYTES_MAX` | 1,024 | Bound on what the plugin reads as one attestation |
| `ATTEST_LOG_EVENTS_MAX` | 10,000 | Bound on the log that the plugin searches |
| `SUPERVISE_RESTART_SECONDS`, `SUPERVISE_STEADY_SECONDS` | 5, 60 | As the units on EC2; when a unit counts as running again |
| `SUPERVISE_STOP_SECONDS_MAX`, `SUPERVISE_UNIT_STOP_SECONDS_MAX` | 110, 90 | Two units of 10 seconds and 90 for the Spaces; below the 120 seconds that ECS waits |
| `SUPERVISE_HOOK_SECONDS_MAX` | 10 | They only look at files |
| `SUPERVISE_LINE_BYTES_MAX`, `SUPERVISE_IO_SECONDS`, `SUPERVISE_CONNECTIONS_MAX` | 1,024, 5, 16 | One request on the socket, and how many at once |
| `SUPERVISE_UNITS_MAX`, `SUPERVISE_INSTANCES_MAX` | 16, 64 | Bounds on tasks and memory |
| `SUPERVISE_LOG_BYTES_MAX` | 10 MiB | Twice for each unit |
| `ATTEST_POLL_SECONDS` | 2 | A first log line was readable after 9 seconds |

Compile-time assertions tie `SUPERVISE_STOP_SECONDS_MAX` to the stop timeout, `MICROVM_TOKEN_MINUTES` to `ATTEST_SECONDS_MAX`, and `FARGATE_SCRIPT_BYTES_MAX` to 65,536.

**Plugin structure.** `AwsBackend` in `rpc.rs` resolves the backend and delegates to a `ComputeBackend` trait with one implementation each in `ec2.rs`, `fargate.rs` and `microvm.rs`. EC2 moves behind the trait in B2, without a change of behaviour.

**SDKs.** New in `kleya-node-aws`: `aws-sdk-ecs`, `aws-sdk-cloudwatchlogs`, `aws-sdk-lambdamicrovms` and `reqwest`, the last with the TLS settings of `kleya-cli`. `aws-sdk-lambdamicrovms` 1.28 needs `aws-runtime` 1.12, and `Cargo.lock` has 1.11, so the lock file moves up. `kleya-enroll-aws` gets a small HTTP/1.1 listener and client for plain `http://`, without the SDK. Each new crate passes `cargo deny`.

**MicroVM calls.**

- Repeat `RunMicrovm` for up to 90 seconds with the same token on 429, 500 and 502–504. A new image version can answer that way at first. `InsufficientCapacityException` also has status 500 and is not repeated, so the plugin looks at the name of the error first.
- A token works once and for all: after the VM has ended, it still returns that VM. Only a new launch, with a new nonce, starts another.
- `endpoint` may come with or without `https://`. Accept both, and only the host suffix given under [attested fingerprints](#proposed-changes).
- Until a program listens, the endpoint answers 502, which `attest` takes as "not yet". A 403 is an error. The headers are `X-aws-proxy-auth` and `X-aws-proxy-port`.
- The `/run` hook does not wait for `kleyad`. It must answer within 60 seconds, and AWS opens the endpoint only after it has.
- `ProviderNodeId` allows 128 characters and the API 256, and AWS does not document the form `microvm-` and a UUID that it uses. If `RunMicrovm` returns another form, the launch calls `TerminateMicrovm` and fails with an error that says so.

**Log lines on Fargate.** The driver is non-blocking by default, so a line can be lost, and the Node repeats it. `attest` reads from the head of the stream, takes the first line that parses and matches, and stops.

**Dry run.** It returns the backend, size, market, disk, image or task definition, and end time. It calls only read actions.

**Dropping rights.** `CommandExt::uid` and `gid` of the standard library are safe functions, and also clear the supplementary groups when root calls them. No `unsafe` is needed.

### Spaces as local copies

The change `2026-12-26-space_without_mount` defines a Space on a host that cannot mount. It is under review on the branch `spec/space-without-mount`. Until it is built, `spaces` is `none` for both backends. B7 then sets it to `copy`. Both backends meet what that change asks for:

| Needed | `fargate` | `microvm` |
|---|---|---|
| Local disk, not `tmpfs`, with room for the workspace, its edits and `repo/` | 100 GiB by default. The size counts for the image too | 125 GB at `8gb`. 32 GB at `2gb` is enough for a small repository only |
| 90 seconds for the last flush after a stop signal | 90 for `kleya-spaced` and 20 for the others, within the 120 of ECS. Spot gives the same two minutes | No signal reaches the container. `kleya terminate` ends the Space first. Edits that no flush has confirmed are lost at the time limit |
| A known end | None on-demand | 8 hours at most, in `expires_at` |
| The bucket and `kleyad` can be reached | Yes | Yes, through relays |

B3 supplies the unit `kleya-spaced`, a template that `kleyad` starts for each Space, and the order at the end. B7 has to supply:

- access to the bucket: a task role `kleya-fargate-task-<region>` for Fargate, never the execution role, and the Space policies of setup on both that role and `kleya-microvm-<region>`. The [consequences of a shared role](2026-12-26-aws_resource_setup.md#proposed-changes) then hold for these Nodes too;
- a warning on the Node and in `kleya list` `SPACE_EXPIRY_WARNING_SECONDS` (900) before a MicroVM ends, and grants that end no later than the VM;
- a live test whether AWS calls the `/terminate` hook at the time limit, and how long it waits. If it does, the supervisor can flush there. The hook port would then stay open to holders of a token, who could stop the Node with it.

### Pull requests

`S…` are those of the [setup change](2026-12-26-aws_resource_setup.md#pull-requests).

| PR | Content | Needs | Test without AWS |
|---|---|---|---|
| B1 | EC2: `--disk`, shutdown behaviour, tags, spot requests, `spot_type` check, `capacity` and `quota` with exit codes 71 and 72 | — | Fake plugin binary, request snapshots, Floci |
| B2 | Backends in `node-provider/v1`, `--backend`, `NodeKind`, the fields of `ProviderNode`, `ComputeBackend` trait | B1 | Fake plugin binary, `unified_cli` |
| B3 | `kleyad supervise`, its `UnitController`, and the container scripts | S1 | Container without systemd in CI, snapshots, the install script in `amazonlinux:2023` |
| B4 | `attested`: `identify`, `attest`, the method of the plugin, `kleya launch` and `kleya node enroll` | B2 | Local metadata server and hook client; fake plugin with a real Node `kleyad` on loopback |
| B5 | Fargate backend and its setup components | S2, B3, B4 | Fake backend, Floci if it has ECS |
| B6 | MicroVM backend and its setup components | S3, B3, B4 | Fake backend |
| B7 | Spaces as local copies on both | B5, B6, and the change without a mount | Live |

**Applied.** B1 has applied its parts of the blocks above to the canonical pages, without `backend` and the other two backends: the disk, `spot_type`, tags, shutdown behaviour and termination in the reference provider, the EC2 column of the capacity and quota table, `--disk`, `disk_gib`, and exit codes 71 and 72. The "Current text" of those blocks is therefore out of date.

B3 has applied its blocks: supervision without systemd, containers, the runtime model, the `Supervise` definitions, and the coverage of the supervisor. It corrected these points, here and there:

- `user` belongs to the configuration, not to each unit, and is never root.
- A unit has an `environment`. The text spoke of what a unit sets, and the schema had no field for it.
- Units can be templates, and a request can name an instance. This was left to B7, but the order at the end and the sum of the stop times depend on it.
- `kleya-attest` has 0 seconds to stop. With 10, the units would add up to 120.
- The directory of the socket belongs to root, not to the development user.
- `kleya-enroll-aws` is only in `/usr/local/libexec/kleya`, because `identify` runs as root.

For the others remain: `identify` and `attest` themselves (B4), for which the tests of B3 use a stub, the check of `FARGATE_SCRIPT_BYTES_MAX` (B5), and the `Dockerfile` (B6).

**Order.** B1 needs nothing else in either change and ships first, together with S1 and S2: larger disks, clear errors and a setup by one command are what EC2 Nodes lack today. Fargate comes before MicroVMs, because it needs no image build. The two changes together have eleven pull requests. Each brings its part of the documentation, the skill and the evals, and applies the blocks above that it implements to the canonical pages. Teardown (S4) removes the components of a backend from the pull request on that adds them.

### Tests

- **Boundaries:** `limit - 1`, `limit` and `limit + 1` for each disk range, the script, the payload, the attestation, the log events that `attest` reads, the duration, the line and the log of the supervisor, its stop times and its number of units. The waits run on a paused clock.
- **Sizes:** every valid Fargate pair, and one invalid neighbour of each vCPU value.
- **Snapshots:** both container scripts, the task definition, the `Dockerfile` and the image request. No snapshot may contain a value that differs between launches.
- **Floci:** EC2 as today, with the disk and tags. Whether it has ECS is unchecked, and Lambda MicroVMs are assumed to be missing.
- **Live, opt-in,** in `docs/e2e-aws.md`, for each backend: launch, `exec`, `copy`, update `kleya-noded`, `list`, `terminate`, and look for leftovers. For a MicroVM also the full 8 hours without traffic through the endpoint, and the end at a short `max_duration_seconds`.

---

## Merge plan

1. Apply each block under Proposed changes to its canonical page, and set the date of each page. The setup change must be merged first, or in the same step, because "AWS resources" comes from it.
2. Fold the `$defs` into the `nodes` schema. Put `NodeKind` and the `Supervise` definitions into the `core` schema, and 71 and 72 into `ExitCode`. Replace the inline node kinds in `NodeProviderInfo`.
3. No page is created under `.specs/`.
4. Set the status of this document to `Merged` with the date, move it to `.specs/changes/merged/`, and add one `../` to its links.
5. In [`.specs/README.md`](../README.md), move its entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

The behaviour of both services was measured with small programs, not with kleya itself. These points remain:

| Assumption | If it is wrong | PR |
|---|---|---|
| `kleyad` pairs through relays from a MicroVM. A relay answered over HTTPS and WebSocket from there | The backend needs a VPC connector and does not ship as specified | B6 |
| A MicroVM without traffic is not suspended within 8 hours. It was watched for 23 minutes with this policy | Lower `max_duration_seconds` to the longest time without suspension | B6 |
| Two builds of the same image at once give two versions or an error that names the conflict | Repeat the build after the other has finished | B6 |
| The wall clock is right when `/run` arrives, as it was in one VM | TLS and grants fail visibly. `identify` would have to wait for the `Date` of an HTTPS reply | B6 |

- `/dev/urandom` gives different values after a restore. AWS documents this, and `kleyad` takes its keys from there.
- Containers cannot get the credentials of the ECS execution role. AWS documents this.
- MicroVMs exist in 21 regions, among them `us-west-1` and `eu-west-1`. In another region the backend fails with `config-invalid`.

**Decisions**

- *Attested enrollment for both new backends.* **No KMS, no task role, no secret in a launch request.** It works with documented behaviour of AWS alone, and the handshake stays as it is.
- *S3 Files is not used.* **It is a shared folder, not a Space.** Both backends can mount it, in a live test after 1.2 seconds on a MicroVM and with about 5 seconds more start time on Fargate. AWS holds the content in plain form and decides by IAM who reads it, so the end-to-end encryption of a Space is lost. `cargo build` took 43 instead of 15 seconds, and 16 instead of 1.6 after one changed file. A new file that a client had looked up before appeared after 7 to 18 seconds. Hard links fail, and with them `git clone --local`. A mount target takes five minutes to create.
- *100 GiB of disk by default.* **More than the 8 GiB of the AMI.** Eight are too few to build a real repository. The disk is billed while the Node exists, and `--disk 8` gives the old size.
- *EC2 keeps `secret`.* **It has a documented condition key and works.** Moving it would gain a simpler setup, and is left as an Open question.
- *No automatic change of zone.* **EC2 client tokens hold for one zone when the request names a subnet.** A second attempt in another zone after an unclear failure could start two instances. The error names the zone, and `subnet_id` chooses another.
- *`spot` stays the default market.* **Also on Fargate.** One default for both is easier to know than two.
- *A longer life for MicroVMs is out of scope.* **No hand-over to a second VM at eight hours.** The Node says when it ends.

**Open questions**

- Is S3 Files worth a change of its own, as an optional shared folder? Recommended: not now. It would suit sources and results that several Nodes share and that AWS may read, with build output on the local disk. Local copies of a Space cover the present need and keep the encryption. Write a change if somebody needs a folder that many Nodes write at once.
- Should EC2 use `attested` too, through `GetConsoleOutput`? It would remove the KMS key, the enrollment policy and the helper's SDK. Recommended: probe how soon the console output appears on Nitro instances, and decide in a change of its own.
- Should `launch` build a missing MicroVM image by itself? Recommended: no. It would turn a start of seconds into one of minutes without notice, and needs the rights of setup.
- Should `[providers.aws]` allow MicroVM egress through an existing VPC connector? Recommended: only when someone needs a private network. It does not bring direct paths, as measured.
- Should the Nodes of one account be kept apart from other operators who may launch there? Recommended: not in this change. Operators who do not trust each other use separate accounts.
