# Change: More AWS compute backends for Nodes

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, core, cli

`kleya launch --backend ec2|fargate|microvm` will place a Node on an EC2 instance, an ECS Fargate task or an AWS Lambda MicroVM. The same `list`, `connect`, `node`, `cap` and `terminate` commands work on all three. EC2 gains a disk size, clear capacity and quota errors, and complete tags. Fargate and MicroVM Nodes prove their identity through a channel that AWS ties to the task or VM, and run without systemd under a small supervisor in `kleyad`. Spaces work on EC2 only. The account resources come from [AWS resource setup and teardown](2026-12-26-aws_resource_setup.md).

---

## Motivation

A Node is an EC2 instance today. It takes about two minutes to start, and its root disk has the 8 GB of the AMI, which is too small to build a real repository. EC2 on-demand exists as `--market on-demand`, but a launch that AWS refuses for lack of capacity or quota shows as a general provider error.

Fargate needs no instance type and no AMI, and has a separate quota. MicroVMs start from a snapshot in which the tools are already installed. Neither has an instance metadata service with a signed identity, a supervisor, or a way for an operator to log in and read a fingerprint. This change supplies what each lacks and says where a backend cannot do what EC2 does.

---

## What each backend can do

| | `ec2` | `fargate` | `microvm` |
|---|---|---|---|
| Node kind | `aws-ec2` | `aws-fargate` | `aws-microvm` |
| Size (`--instance-type`) | EC2 type, `m8g.xlarge` | `<n>vcpu-<n>gb`, `4vcpu-16gb` | `0.5gb`, `1gb`, `2gb`, `4gb`, `8gb` |
| Market | `spot`, `on-demand` | `spot` (`FARGATE_SPOT`), `on-demand` | None |
| Disk | 8–16,384 GiB, default 100 | 21–200 GiB, default 100 | Fixed by size, 128 GB at `8gb` |
| Longest life | Unlimited | Unlimited on-demand | 8 hours |
| Spaces | Yes | No: AWS allows no mounts | No, until [verified](#assumptions-and-open-questions) |
| Enrollment | `secret`, `fingerprint` | `attested` | `attested` |
| Inbound network | None | None | HTTPS endpoint of AWS, by token |
| Stop and start again | No | No | No |

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Add backends, `attest`, richer `ProviderNode`, error codes; specify the three AWS backends |
| [`nodes/specs/00-overview.md`](../nodes/specs/00-overview.md) | Add the node kinds |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Give the readiness default of the new kinds |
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
> A provider offers one or more backends: ways to run a Node that share an account and credentials. `NodeProviderInfo.backends` lists them, with the node kind, enrollment modes and markets of each, and whether it can hold a Space. The first enrollment mode is the default. A provider with one kind of machine lists one backend.
>
> `kleya` passes `--backend` as `NodeLaunchSpec.backend`, or null for the plugin to use its configured one. Size, market and disk are passed the same way. The plugin, not `kleya`, knows which values a backend takes, and refuses others with `config-invalid` and the list of valid ones. It never ignores a value.
>
> `kleya` refuses `--space` and the `spaces` capability for a backend with `spaces: false` before it launches anything. The capability is dropped without an error if it comes from `capabilities.enabled` and not from the command line, and stderr says so.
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

> `backend` (default `ec2`), `market` (`spot` / `on-demand`, default `spot`; not used by `microvm`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, refused with `on-demand`),

Current text:

> resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` setting `Encrypted = true`

New text:

> resolves the AMI's `RootDeviceName` and root `Ebs` defaults (`VolumeSize`, `VolumeType`, `Iops`, `Throughput`) via `ec2:DescribeImages` and passes a `BlockDeviceMapping` with the size `disk_gib`, which may not be smaller than that of the AMI, and with `Encrypted = true`

Current text:

> and tags instances with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`.

New text:

> and tags the instance, its volumes, its network interface, a spot request and the security group with `Name`, `kleya:managed=true`, and `kleya:transport=iroh`. `InstanceInitiatedShutdownBehavior` is `terminate`, so an instance that shuts itself down leaves no volume behind.

### `nodes/specs/05-compute-provider-plugins.md` → Identity and lookup (Add)

A new section after "Reference AWS provider":

> ## AWS Node identifiers and lookup
>
> | Form of `ProviderNodeId` | Backend |
> |---|---|
> | `i-` and hexadecimal digits | `ec2` |
> | 32 lowercase hexadecimal digits: the task ID | `fargate` |
> | Any other: the MicroVM ID | `microvm` |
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
> **What makes a Node managed.** On EC2 it is the tag. A Fargate task is managed if it runs in the `kleya` cluster of setup and its task definition family begins with `kleya-node-`. ECS deletes the tags of a stopped task, so tags supply only the name, and the container override in `DescribeTasks` supplies it afterwards. A MicroVM cannot carry tags or a name. It is managed if it runs from an image that carries kleya's tags, and nothing but `kleya launch` runs those images. Its name is known only to the host that launched it, from its `HostBinding`; other hosts see the ID.
>
> **`list`** reads EC2 with the tag filter, Fargate with `ListTasks` for `RUNNING` in the cluster and `DescribeTasks`, and MicroVMs with `ListMicrovms` for each tagged image. A backend that was never set up has none. If AWS denies access to a backend, the reply names it in `unread`, `kleya` prints that on stderr, and the rest is listed. Any other failure fails the command, so that a missing Node is never taken for a terminated one.
>
> **`find-by-nonce`** uses the client token on EC2 and `startedBy` on Fargate. A MicroVM cannot be found this way, and the answer is empty. A `RunMicrovm` whose reply is lost is repeated with the same client token. A MicroVM that is lost all the same appears in `list` and ends by itself at its time limit.

### `nodes/specs/05-compute-provider-plugins.md` → Fargate backend (Add)

> ## Fargate backend
>
> - **Resources.** [Setup](#aws-resources) with `--backend fargate` creates the ECS cluster `kleya` with the capacity providers `FARGATE` and `FARGATE_SPOT`, the log group `/kleya/fargate/<region>` with a retention of `FARGATE_LOG_RETENTION_DAYS` (7), and the execution role `kleya-fargate-<region>`, which may only create streams and put events in that group. The task has no task role, and therefore no AWS credentials.
> - **Task definition.** The launch registers it in the family `kleya-node-<arch>`, with kleya's tags and `kleya:digest`, the `BLAKE3` of its content. If the newest revision has the same digest, it is used again. It has one container `node`, `initProcessEnabled`, a stop timeout of 120 seconds, and the log driver `awslogs` with the stream prefix `kleya`.
> - **Image.** `public.ecr.aws/amazonlinux/amazonlinux:2023`, unless `fargate.image` names another image based on Amazon Linux 2023. Nobody builds or hosts an image for kleya. The container's command is the [start script](../../05-bootstrap-rendering.md#containers), which installs the development environment of the EC2 bootstrap and the pinned binaries at every start. That takes minutes of billed time. With `fargate.image` the script leaves the development environment to that image and installs only what kleya needs.
> - **Run.** `RunTask` with the size, `ephemeralStorage` and public configuration as overrides, `launch_nonce` as `clientToken` and `startedBy`, a public address in a public subnet, and the zero-ingress `kleya-service` group. Any entry in `failures` is an error although the call succeeded.
> - **Size.** The vCPU and memory pairs that Fargate documents, from `0.25vcpu-0.5gb` to `32vcpu-244gb`. The default quota of a new account is 6 vCPU for each market, which one default Node of 4 vCPU nearly fills.
> - **Spot.** AWS sends `SIGTERM` two minutes before it takes the task. The supervisor stops the daemons, and the Node is gone. There is no fallback to on-demand.
> - **No Spaces.** Fargate gives a container neither `CAP_SYS_ADMIN` nor a privileged mode, so nothing can be mounted there, neither the loopback NFS server of Spaces nor FUSE. `kleya node copy` and Git remotes move files instead. `kleya launch --backend fargate --space …` exits `2` and names `--backend ec2`.
> - **Terminate.** `StopTask`. The task stays visible for about an hour as `terminated`.

### `nodes/specs/05-compute-provider-plugins.md` → MicroVM backend (Add)

> ## MicroVM backend
>
> - **Resources.** [Setup](#aws-resources) with `--backend microvm` creates:
>
>   | Resource | Name | Content |
>   |---|---|---|
>   | S3 bucket | `kleya-artifacts-<region>-<hash>` | The build archives. Same settings as the Space bucket. Belongs to kleya alone, so teardown empties and deletes it |
>   | Build role | `kleya-microvm-build-<region>` | Read the archives, write build logs |
>   | Execution role | `kleya-microvm-<region>` | No permission. It exists so that a Node never runs with the build role |
>   | Image | `kleya-node-<size>-<arch>` | One for each size in `microvm.sizes`, with kleya's tags and `kleya:digest` |
>
> - **Who builds the image.** Lambda does, in the operator's account, from a zip with a `Dockerfile` and the [install script](../../05-bootstrap-rendering.md#containers). The container base is `public.ecr.aws/lambda/microvms:al2023-minimal`, whose OpenSSL is safe to snapshot. A build takes minutes, and setup waits for it with `pending` answers. Size, architecture and capabilities are fixed in the image.
> - **When it is out of date.** `kleya:digest` covers the archive, the size, the architecture and the hooks. It is set only when the build has succeeded. A launch whose digest differs, for example after `kleya update`, is refused with `config-invalid` and names the setup command. Setup then builds a new version. It also does so when the Lambda base image version is no longer `AVAILABLE`. It deletes versions beyond the newest `MICROVM_IMAGE_VERSIONS_KEPT` (3) from which no VM runs.
> - **Nothing unique in the snapshot.** Every VM of an image starts with the same memory and disk. While the image is built, only `kleya-enroll-aws identify` runs. No key, nonce or random value is made before `/run`, and every daemon starts after it.
> - **Run.** `RunMicrovm` with the image version that the digest was checked for, the execution role, `launch_nonce` as `clientToken`, `HTTP_INGRESS`, `INTERNET_EGRESS`, runtime logging off, and the public configuration as `runHookPayload`.
> - **Not suspended.** AWS counts only traffic through its endpoint as activity, and a Node has none there. The idle policy therefore sets `maxIdleDurationSeconds` to 28,800, the longest life of a VM, `suspendedDurationSeconds` to 0 and `autoResumeEnabled` to false. kleya never suspends a Node.
> - **Eight hours.** AWS ends the VM after `microvm.max_duration_seconds`, at most and by default 28,800, whatever runs on it. Its disk is lost. `kleya launch` and `kleya list` show when. Nothing extends it.
> - **Burst.** The size is the baseline. AWS lets the VM use up to four times that and bills what is used above it.
> - **No Spaces.** The `spaces` field of the backend is false.
> - **Terminate.** `TerminateMicrovm`.

### `nodes/specs/05-compute-provider-plugins.md` → Capacity and quota (Add)

> ## AWS capacity and quota errors
>
> | Code | EC2 | ECS | Lambda MicroVMs |
> |---|---|---|---|
> | `capacity` | `InsufficientInstanceCapacity`, `InsufficientFreeAddressesInSubnet`, `SpotMaxPriceTooLow` | A failure or stop reason that says `Capacity is unavailable at this time`, stop code `SpotInterruption` before `RUNNING` | `InsufficientCapacityException` |
> | `quota` | `VcpuLimitExceeded`, `InstanceLimitExceeded`, `MaxSpotInstanceCountExceeded` | A message that names the vCPU limit | `ServiceQuotaExceededException` |
>
> The message names the size, market, region and, on EC2, the zone, and what to change. A quota message has the code to ask an increase for: `L-1216C47A` for on-demand and `L-34B43A08` for spot instances, `L-3032A538` for Fargate and `L-36FBB829` for Fargate Spot. The plugin does not try another zone, size or market by itself.

### `nodes/specs/05-compute-provider-plugins.md` → AWS resources (Modify)

The section comes from the [setup change](2026-12-26-aws_resource_setup.md) and is not on the canonical page yet. Current text there:

> Other backends add components of their own.

New text:

> The [Fargate](#fargate-backend) and [MicroVM](#microvm-backend) backends add the components that their sections name.

Added after "Permissions of the operator":

> The trust policies of the execution and build roles name `ecs-tasks.<dns-suffix>` or `lambda.<dns-suffix>` and require `aws:SourceAccount`. `iam:PassRole` for each role is limited to that service.
>
> | Backend | Further actions to launch, list and terminate | Further actions to set up and tear down |
> |---|---|---|
> | `fargate` | `ecs:RunTask`, `ecs:StopTask`, `ecs:ListTasks`, `ecs:DescribeTasks`, `ecs:DescribeClusters`, `ecs:RegisterTaskDefinition`, `ecs:DescribeTaskDefinition`, `ecs:TagResource`, `iam:PassRole`, `logs:GetLogEvents` | `ecs:CreateCluster`, `ecs:PutClusterCapacityProviders`, `ecs:DeleteCluster`, `ecs:ListTaskDefinitions`, `ecs:DeregisterTaskDefinition`, `ecs:DeleteTaskDefinitions`, `logs:CreateLogGroup`, `logs:PutRetentionPolicy`, `logs:TagResource`, `logs:DescribeLogGroups`, `logs:DeleteLogGroup`, `iam:CreateServiceLinkedRole` for ECS |
> | `microvm` | `lambda:RunMicrovm`, `lambda:GetMicrovm`, `lambda:ListMicrovms`, `lambda:TerminateMicrovm`, `lambda:CreateMicrovmAuthToken`, `lambda:PassNetworkConnector`, `lambda:GetMicrovmImage`, `lambda:ListMicrovmImages`, `lambda:ListTags`, `iam:PassRole` | `lambda:CreateMicrovmImage`, `lambda:UpdateMicrovmImage`, `lambda:DeleteMicrovmImage`, `lambda:ListMicrovmImageVersions`, `lambda:DeleteMicrovmImageVersion`, `lambda:ListManagedMicrovmImageVersions`, `lambda:TagResource`, `s3:PutObject`, `s3:DeleteObject` on the artifact bucket |

### `nodes/specs/05-compute-provider-plugins.md` → Decisions (Add)

> - *Backends inside one provider.* **`--backend` on `aws`, not providers `aws-fargate` and `aws-microvm`.** They share the account, the configuration, the setup and the list. Three plugins would show three lists and triple the release binaries.
> - *`--instance-type` names the size on every backend.* **No second flag.** The value has the form that the backend uses, and a wrong form is refused with examples.
> - *No image of our own for Fargate.* **Install at start.** A published image would need a registry account, a build for each release and architecture, and trust in one more channel. A private one needs a builder in the operator's account, which Fargate does not have.
> - *One MicroVM image for each size.* **Lambda fixes the size when it builds.** The default is the largest size, because it is the only one with 128 GB of disk.
> - *No VPC connector.* **MicroVMs use the internet egress of AWS.** A connector needs subnets, a role, addresses that cost money while idle and about ten minutes to create. Relays over HTTPS work without one.
> - *Refuse Spaces where they cannot work.* **No partial Space on Fargate.** A read-only copy or an export without a mount would be another product with the same name.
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
> | `aws-fargate` | Task metadata endpoint | First valid line of the log stream `kleya/node/<task-id>` | ECS names the stream. Only the execution role can write to it, and containers cannot get its credentials |
> | `aws-microvm` | `microvmId` in the `/run` hook | `GET /kleya/attestation` on port `MICROVM_ATTEST_PORT` (8476), through the HTTPS endpoint of the VM | AWS routes the endpoint, and the token is valid for this VM and this port only |
>
> **What this proves, and to whom.** The controller learns that AWS delivered the fingerprint from the task or VM that its own credentials started. It does not trust the network, other Nodes, or other tasks. It does trust AWS, as `secret` does. Someone who can write to the log group as an administrator of the account, or who can replace the task, could name another fingerprint; an administrator could equally change the key policy of `secret`. Nothing in the exchange is secret, so nothing can leak from the task definition, the overrides, the log or the run payload.
>
> **What it does not do.** Unlike `secret`, it needs no key and no role on the Node. The fingerprint is read before any program of the operator runs. A later line in the log, or a later program on port 8476, is never read.
>
> **On a MicroVM the endpoint stays open.** AWS has no way to change it while the VM runs. Whoever may call `lambda:CreateMicrovmAuthToken` for it can reach any port on which a program listens, on all addresses. This is the one Node without a closed inbound side. The program behind the hooks and the one on port 8476 end when they are no longer needed. `docs/nodes.md` tells operators to bind servers to `127.0.0.1`.

### `core/specs/01-identity-and-enrollment.md` → One-shot workload enrollment helper (`enroll-provider/v1`) (Modify)

Current text:

> Run with the single argument `--version` it prints its name and version and exits without reading stdin.

New text:

> Run with the single argument `--version` it prints its name and version and exits without reading stdin. On Fargate and MicroVM Nodes the same binary has two other commands, which use neither the SDK nor credentials:
>   - `kleya-enroll-aws identify --backend fargate|microvm` runs once as root before the daemons. On Fargate it reads `${ECS_CONTAINER_METADATA_URI_V4}/task`. On a MicroVM it listens on `MICROVM_HOOK_PORT` (9000), answers `/ready` with 200, waits for `/run`, writes the files, answers 200 and exits. It accepts one `/run`.
>   - `kleya-enroll-aws attest --backend fargate|microvm` runs as the development user once `kleyad` has an identity. On Fargate it prints the line every `ATTEST_REPEAT_SECONDS` (10), because the log driver may drop lines. On a MicroVM it serves it. It exits when `binding.json` is `paired`, or after `ATTEST_SECONDS_MAX` (900).

### `core/specs/01-identity-and-enrollment.md` → Decisions (Modify)

Current text:

> carrying `node_kind` (`NodeKind`: `aws-ec2`, `bare-metal`, `macos`, `container`)

New text:

> carrying `node_kind` (`NodeKind`: `aws-ec2`, `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, `container`)

A new Decision:

> - *Attest the fingerprint; do not seal a secret.* **Fargate and MicroVMs use a public value on a channel that AWS ties to the workload.** KMS has no condition key for a task or a MicroVM. With one role for all Nodes, any of them could open an envelope meant for another. A policy on `aws:userid` would rest on session names that AWS does not document, and a role for each launch would give everyone who launches the right to create roles.

### `core/specs/04-supervision-and-updates.md` → Supervision without systemd (Add)

A new section after "Independent unit topology":

> ## Supervision without systemd
>
> Containers on Fargate and MicroVMs have no systemd. There `kleyad supervise --config /etc/kleya/supervise.json` runs the units:
>
> - It starts as root and runs each unit as the account that the configuration names. The file must belong to root and be writable by nobody else. The units are `kleyad`, `kleya-noded` and, until pairing, `kleya-attest`.
> - A unit that ends with a failure is started again after `SUPERVISE_RESTART_SECONDS` (5), as `Restart=on-failure` does. Before `kleyad` starts it runs `kleyad-restore`, and after each stop `kleyad-unconfirmed`. Updates, probation and rollback therefore work as on EC2.
> - It listens on `/run/kleya/supervise.sock`, which only the development user can open. `kleyad serve --system-node --supervisor` restarts units and asks for their state there, instead of through `sudo systemctl`. Only units in the configuration can be named. `EnableCapability` for `nodes` succeeds. `DisableCapability` is refused with `io`.
> - On `SIGTERM` it stops the units in reverse order, waits up to `SUPERVISE_STOP_SECONDS` (90) for all of them, then ends what is left and exits. AWS sends it when it ends a task.
> - If it is process 1, it runs itself as a child and collects the exit status of orphaned processes.
>
> Two things that systemd does are missing. A unit has no memory limit of its own, and processes that a killed `kleya-noded` leaves behind go on until they end or the Node does.

### `core/specs/04-supervision-and-updates.md` → Decisions (Add)

> - *A supervisor in `kleyad`.* **No systemd in the container, and no further binary.** systemd needs cgroup and mount rights that Fargate does not give. A shell loop could not answer requests or keep the rollback rules. `kleyad` is on every Node already, and the code has no cloud SDK.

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
> Fargate and MicroVM Nodes use the same assets without systemd, `cloud-init` or the SSH units. `kleya-node-aws` renders two scripts:
>
> - **Install**, as root: the packages, the account `ec2-user` with the `sudo` rights of the EC2 image, the [development environment](#template-body) unless `fargate.image` is set, the pinned binaries including `kleya-enroll-aws`, `kleyad-restore`, `kleyad-unconfirmed`, and `supervise.json`.
> - **Start**: `kleya-enroll-aws identify`, then `exec kleyad supervise`.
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

> With `attested`, `kleya` then asks the plugin for the fingerprint, within the readiness budget, and enrolls with it. `--no-wait-bootstrap` still waits for that, because only the plugin of this launch can read it. If the wait is interrupted, `kleya node enroll HANDLE` without `--fingerprint` asks again while the Node still publishes it.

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

> - Exercise each AWS backend through `node-provider/v1` against a fake that rejects unexpected calls: launch, a lost reply, `failures` in a successful `RunTask`, every state of the table, capacity and quota errors, `list` with one backend denied, and terminate. Check that a value which a backend does not take is refused.
> - Exercise attested enrollment with real daemons: `identify` and `attest` against a local metadata server and a local hook client, then a handshake over loopback. Refuse an attestation with another `host_id` or `nonce`, a second `/run`, and a Node whose keys do not match the fingerprint.
> - Exercise `kleyad supervise` in a container without systemd: restart after a crash, an update that is confirmed, one that is rolled back, `SIGTERM`, orphaned processes as process 1, and a configuration that others can write.

### `00-overview.md` → Non-goals (Modify)

Current text:

> - Cost reporting.

New text:

> - Cost reporting. `kleya launch --dry-run` and `kleya list` show size, market, disk and end time, not prices.
> - Amazon ECS Managed Instances. They can give a container the right to mount, but they are instances that AWS runs in the operator's account, with their own capacity provider and life cycle. For that case EC2 Nodes are simpler and already work.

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
        "spaces": { "type": "boolean" }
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
          "description": "Empty for a development build, which needs artifacts in provider_config.",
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
    "SuperviseConfig": {
      "description": "/etc/kleya/supervise.json. Moves to the core schema on merge.",
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "units"],
      "properties": {
        "version": { "const": 1 },
        "units": {
          "type": "array",
          "minItems": 1,
          "maxItems": 16,
          "description": "Started in this order.",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name", "user", "argv", "restart"],
            "properties": {
              "name": { "type": "string", "pattern": "^kleya[a-z0-9-]{0,31}$" },
              "user": { "type": "string", "pattern": "^[a-z_][a-z0-9_-]{0,31}$" },
              "argv": { "type": "array", "minItems": 1, "maxItems": 32, "items": { "type": "string", "maxLength": 4096 } },
              "restart": { "enum": ["on-failure", "never"] },
              "pre_start": { "type": ["string", "null"], "pattern": "^/" },
              "post_stop": { "type": ["string", "null"], "pattern": "^/" }
            }
          }
        }
      }
    }
  }
}
```

The provider error codes gain `capacity` and `quota`. `HostBinding` keeps its shape and gets only the longer `NodeKind`.

---

## Implementation notes

**Limits.** `node-core` owns those that both ends of a protocol need, `kleya-node-aws` those of AWS, and `kleya-daemon` those of the supervisor.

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
| `SUPERVISE_RESTART_SECONDS`, `SUPERVISE_STOP_SECONDS` | 5, 90 | As the units on EC2; below the 120 seconds that ECS waits |

Compile-time assertions tie `SUPERVISE_STOP_SECONDS` to the stop timeout, `MICROVM_TOKEN_MINUTES` to `ATTEST_SECONDS_MAX`, and `FARGATE_SCRIPT_BYTES_MAX` to 65,536.

**Plugin structure.** `AwsBackend` in `rpc.rs` resolves the backend and delegates to a `ComputeBackend` trait with one implementation each in `ec2.rs`, `fargate.rs` and `microvm.rs`. EC2 moves behind the trait without a change of behaviour in the first PR.

**SDKs.** New in `kleya-node-aws`: `aws-sdk-ecs`, `aws-sdk-cloudwatchlogs`, `aws-sdk-lambdamicrovms` and `reqwest`, the last with the TLS settings of `kleya-cli`. `aws-sdk-lambdamicrovms` 1.28 needs `aws-runtime` 1.12, and `Cargo.lock` has 1.11, so the lock file moves up. `kleya-enroll-aws` gets a small HTTP/1.1 listener and client for plain `http://`, without the SDK. Each new crate passes `cargo deny`.

**MicroVM calls.**

- Repeat `RunMicrovm` for up to 90 seconds with the same token on 429, 500 and 502–504. A new image version can answer that way at first.
- `endpoint` may come with or without `https://`. Accept both, and no host outside `.on.aws`.
- The `/run` hook does not wait for `kleyad`. It must answer within 60 seconds, and AWS opens the endpoint only after it has.
- `ProviderNodeId` allows 128 characters and the API 256. A longer ID fails the launch after `TerminateMicrovm`, with an error that says so.

**Log lines on Fargate.** The driver is non-blocking by default, so a line can be lost. `attest` reads from the head of the stream, takes the first line that parses and matches, and stops.

**Dry run.** It returns the backend, size, market, disk, image or task definition, and end time. It calls only read actions.

### Pull requests

`S…` are those of the [setup change](2026-12-26-aws_resource_setup.md#pull-requests).

| PR | Content | Needs | Test without AWS |
|---|---|---|---|
| B1 | Backends in `node-provider/v1`, new fields and error codes, exit codes 71 and 72, `--backend`, `--disk`, `NodeKind`, `ComputeBackend` trait | — | Fake plugin binary, `unified_cli` |
| B2 | EC2: disk, shutdown behaviour, tags, errors, `spot_type` check | B1 | Request snapshots, Floci |
| B3 | `kleyad supervise`, its `UnitController` | — | Container without systemd in CI |
| B4 | `kleya-enroll-aws identify` and `attest` | — | Local metadata server and hook client |
| B5 | `attested` in `kleya launch` and `kleya node enroll`, method `attest` | B1 | Fake plugin with a real Node `kleyad` on loopback |
| B6 | Container scripts in `kleya-bootstrap-assets` and `kleya-node-aws` | S2, B3, B4 | Snapshots; run the install script in `amazonlinux:2023` |
| B7 | Fargate backend and its setup components | S3, B5, B6 | Fake backend, Floci if it has ECS |
| B8 | MicroVM backend and its setup components | S3, S4, B5, B6 | Fake backend |
| B9 | Spaces on MicroVMs. Only if the probe below succeeds | B8 | Live |
| B10 | Documentation, skill and evals | B2, B7, B8 | Links, skill package check |

B1, B3 and B4 can start at once, together with S1 and S2. B7 and B8 touch different files. Each PR applies the blocks above that it implements to the canonical pages.

### Tests

- **Boundaries:** `limit - 1`, `limit` and `limit + 1` for each disk range, the script, the payload, the attestation and the duration.
- **Sizes:** every valid Fargate pair, and one invalid neighbour of each vCPU value.
- **Snapshots:** both container scripts, the task definition, the `Dockerfile` and the image request. No snapshot may contain a value that differs between launches.
- **Floci:** EC2 as today, with the disk and tags. Whether it has ECS is unchecked, and Lambda MicroVMs are assumed to be missing.
- **Live, opt-in,** in `docs/e2e-aws.md`, for each backend: launch, `exec`, `copy`, update `kleya-noded`, `list`, `terminate`, and look for leftovers. For a MicroVM also one hour without traffic, and the end at a short `max_duration_seconds`.

---

## Merge plan

1. Apply each block under Proposed changes to its canonical page, and set the date of each page. The setup change must be merged first, or in the same step, because "AWS resources" comes from it.
2. Fold the `$defs` into the `nodes` schema. Put `NodeKind` and `SuperviseConfig` into the `core` schema, and 71 and 72 into `ExitCode`. Replace the inline node kinds in `NodeProviderInfo`.
3. No page is created under `.specs/`.
4. Set the status of this document to `Merged` with the date, move it to `.specs/changes/merged/`, and add one `../` to its links.
5. In [`.specs/README.md`](../README.md), move its entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

AWS does not document the following. A live probe settles each before the PR that depends on it is merged.

| Assumption | If it is wrong | PR |
|---|---|---|
| A Fargate task can send UDP to the internet | The Node uses `iroh` relays over HTTPS. Slower, nothing else changes | B7 |
| A MicroVM with `INTERNET_EGRESS` cannot send UDP, but reaches relays over HTTPS | If UDP works, direct paths are used without a change. If relays fail too, the backend needs a VPC connector and is not shipped as specified | B8 |
| The idle policy above is accepted, and no VM is suspended under it | Leave the policy out, if the probe shows that this prevents suspension. Otherwise lower `max_duration_seconds` to the longest idle time without suspension | B8 |
| Repeating `RunMicrovm` with the same token returns the same VM | A lost reply can leave a second VM, which `list` shows and which ends after 8 hours at most | B8 |
| A program on port 8476 is reachable through the endpoint once `/run` has answered | Serve the attestation on 8080, the default port | B8 |
| Hooks arrive on the configured port | Use 9000, which the design does already | B8 |
| The wall clock is right after a restore | `identify` waits until it is within a minute of the `Date` of an HTTPS reply | B8 |
| `lambda.amazonaws.com` sends `aws:SourceAccount` when it assumes the roles of MicroVMs | Leave that condition out of these two trust policies | B8 |
| `dnf`, `sudo` and the development tools install on `al2023-minimal` during a build | Use `amazonlinux:2023` with `openssl-snapsafe-libs` | B6, B8 |

- `/dev/urandom` gives different values after a restore. AWS documents this, and `kleyad` takes its keys from there.
- Containers cannot get the credentials of the ECS execution role. AWS documents this.
- MicroVMs exist in 21 regions, among them `us-west-1` and `eu-west-1`. In another region the backend fails with `config-invalid`.

**Decisions**

- *Attested enrollment for both new backends.* **No KMS, no task role, no secret in a launch request.** It works with documented behaviour of AWS alone, and the handshake stays as it is.
- *EC2 keeps `secret`.* **It has a documented condition key and works.** Moving it would gain a simpler setup, and is left as an Open question.
- *No automatic change of zone.* **EC2 client tokens are zonal.** A second attempt in another zone after an unclear failure could start two instances. The error names the zone, and `subnet_id` chooses another.
- *`spot` stays the default market.* **Also on Fargate.** One default for both is easier to know than two.
- *A longer life for MicroVMs is out of scope.* **No hand-over to a second VM at eight hours.** The Node says when it ends.

**Open questions**

- Can Spaces run on a MicroVM? With `additionalOsCapabilities: ["ALL"]` AWS allows mounts, but whether its kernel can mount NFSv3 from `127.0.0.1` is not documented. Recommended: probe it. If it works, B9 sets the capability in the image, adds `kleya-spaced` as a unit for each Space, gives the execution role the Space policies of setup, sets `spaces: true`, and warns `SPACE_EXPIRY_WARNING_SECONDS` before the end. If not, MicroVMs stay without Spaces, and the table above says so.
- Should EC2 use `attested` too, through `GetConsoleOutput`? It would remove the KMS key, the enrollment policy and the helper's SDK. Recommended: probe how soon the console output appears on Nitro instances, and decide in a change of its own.
- Should `launch` build a missing MicroVM image by itself? Recommended: no. It would turn a start of seconds into one of minutes without notice, and needs the rights of setup.
- Should `[providers.aws]` allow MicroVM egress through an existing VPC connector? Recommended: only when someone needs a private network or direct UDP paths.
