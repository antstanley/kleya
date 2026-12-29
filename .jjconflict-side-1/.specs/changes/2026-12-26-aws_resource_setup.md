# Change: AWS resource setup and teardown

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** cli, nodes

`kleya node provider setup aws` will create everything that kleya needs in an AWS account and region, and `kleya node provider teardown aws` will remove it. Both show a plan and ask before they change anything. Launches will find these resources by name and check their ownership tags, so the two `KLEYA_AWS_ENROLLMENT_*` variables go away, and `kleya` will read the SHA-256 pins of its own release by itself. The backends that use these resources are specified in [More AWS compute backends for Nodes](2026-12-26-aws_compute_backends.md).

---

## Motivation

A first launch with the default enrollment and a Space needs an S3 bucket with a public access block and a lifecycle rule, a KMS key and alias, an IAM role with two policies, an instance profile, two environment variables with ARNs, and a config file with region, profile and the SHA-256 digests of five release binaries. An operator makes all of it by hand from the text of `docs/nodes.md` and `docs/spaces.md`. Every new release needs new digests.

Handmade resources also have no owner. Nothing says which role or bucket belongs to kleya, so nothing can check, update or remove them safely.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `setup` and `teardown` to the compute provider group; add a section on both |
| [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md) | Resolve first-boot digests from the release |
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Add `setup-plan` and `setup-step`; replace the enrollment variables; add the AWS resource graph |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add the commands; correct the note on provider variables |
| [`03-configuration.md`](../03-configuration.md) | Add the setup fields of `[providers.aws]` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Take digests from the launch request |
| [`07-error-model.md`](../07-error-model.md) | Map setup outcomes to exit codes |
| [`08-testing.md`](../08-testing.md) | Add setup coverage |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Remove the enrollment variables |
| [`00-overview.md`](../00-overview.md) | Allow a second region for the bucket |
| [`architecture-principles.md`](../architecture-principles.md) | Let `kleya-node-aws` link the S3 SDK for setup |
| [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) | Add and extend the `$defs` under [Type changes](#type-changes) |

User documentation changes in the same delivery: a new `docs/aws-setup.md`, and [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/getting-started.md`](../../docs/getting-started.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md) and [`skills/using-kleya/`](../../skills/using-kleya/SKILL.md) with its evals.

---

## Proposed changes

### `cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Compute providers** | `kleya node provider list\|enable\|disable\|update` | No | None |

New text:

> | **Compute providers** | `kleya node provider list\|enable\|disable\|update` | No | None |
> | **Provider resources** | `kleya node provider setup\|teardown <provider>` | Yes | None |

### `cli/specs/01-command-tree.md` → Provider setup and teardown (Add)

A new section before "Node revocation":

> ## Provider setup and teardown
>
> ```text
> kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
>                                      [--space-access BUCKET/PREFIX]... [--account ID]
>                                      [--dry-run] [--yes] [--json]
> kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]...
>                                      [--delete-space-bucket NAME] [--delete-enrollment-key]
>                                      [--account ID] [--dry-run] [--yes] [--json]
> ```
>
> `--profile` and `--region` are the global flags. With them, no config file is needed. `--region` is the region of the Nodes, and `--space-region` that of the Space bucket. The words "bucket" and "account" mean what the provider says they mean; a provider without setup answers `config-invalid`, and the command exits `2`.
>
> 1. **Plan.** `kleya` starts the plugin and sends `setup-plan`. The plugin reads the account and answers with a `SetupPlan`: the account and region, the caller, and one `SetupStep` for each resource, in the order in which they are carried out. Reading changes nothing.
> 2. **Show.** `kleya` prints the plan to stderr, and to stdout with `--dry-run`. Each line has the action, the kind, the name and what changes. Actions are `create`, `update`, `keep`, `delete` and `conflict`. Steps that cost money while idle say so.
> 3. **Stop on conflict.** A plan with a `conflict` is never applied. The command exits `2` and names each resource, why it is not kleya's, and what the operator can do.
> 4. **Confirm.** The question names the account, the region and the number of changes, and defaults to no. `--yes` answers it, but only if the account is pinned by `--account` or `[providers.<name>] account_id`. A plan without changes asks nothing and exits `0`. Without a terminal and without `--yes` the command exits `2` and changes nothing.
> 5. **Apply.** `kleya` sends one `setup-step` for each step that changes something, in order, and prints a line on stderr when it is done. A step that finds its work already done, because another operator was faster, is done too. A step that answers `pending` is sent again after `SETUP_STEP_POLL_SECONDS` (5), for at most `SETUP_STEP_WAIT_SECONDS_MAX` (1,800).
> 6. **Finish.** `setup` prints what to run next, for example `kleya space init work --bucket … --prefix work --region …`. `teardown` names everything that it kept and what that costs.
>
> **Pinned account.** `--account` and `account_id` must agree if both are given. The plugin compares the pin with `sts:GetCallerIdentity` before any other call and refuses a difference with `config-invalid`. `account_id` also applies to `launch`, `list` and `terminate`.
>
> **Interruption and failure.** The first step that fails ends the command. It names the step, says what has been done, and repeats the command that continues. Nothing is rolled back. A repeated `setup` plans again from what exists, so finished steps become `keep`. SIGINT ends the wait and starts no further step. A call that AWS has already accepted takes effect.
>
> **What `teardown` does not do.** It refuses with exit `2` while the region has Nodes that kleya manages and that are not `terminated`, and names them. It does the same for an instance that kleya did not start, if that uses the role of the Nodes. If it cannot list them, it fails. A Node that somebody launches during the teardown can come up without its role; `kleya terminate` removes it. Without `--delete-enrollment-key` it keeps the key. It never deletes a Space bucket unless `--delete-space-bucket` names it, and never one that holds an object: the operator empties it first, with other tools. `--yes` stands for neither flag. With `--space-access` it removes only that access and nothing else, also while Nodes run, and does not accept the two `--delete-*` flags.
>
> **JSON.** With `--json`, stdout carries one `SetupReport` in a `data` envelope: the plan, and the outcome of each step that changes something. It is printed also after a conflict, a declined question, a failed step and SIGINT, with `not-started` for each step that was not sent. If no plan could be made, stdout stays empty. Everything else goes to stderr.

### `cli/specs/01-command-tree.md` → Decisions (Add)

> - *Plan, then ask, then apply.* **The plan is made by the plugin and shown by `kleya`.** Only the plugin has the cloud SDK. Only `kleya` has the terminal. One plugin process serves the whole command, so the plan that is applied is the one that was shown.
> - *One request for each step.* **`node-provider/v1` has one reply for each request.** Progress and SIGINT then work without a new kind of message.
> - *No lock between operators.* **Two setups may run at once.** Each step reads the resource again, and every create call either fails for the second caller or, for the KMS key, leaves a spare that the same step removes. A lock would need a resource of its own and a rule for a holder that died.
> - *`--yes` needs a pinned account.* **A script must say which account it means.** On a terminal the question shows the account. Without the question nobody would see that a profile points elsewhere.

### `cli/specs/02-capability-lifecycle.md` → First-boot digests (Add)

A new section after "Release binaries":

> ## First-boot digests
>
> A launched Node downloads its binaries on first boot and checks them with `sha256sum`, before any kleya program runs there. `kleya` finds the digests itself:
>
> 1. `kleya` compares the commit of the release `v<its own version>` with its own revision. If there is no such release, the commit differs, or `kleya` was built from uncommitted changes, it is a development build. A release that cannot be read is `Io` (74), and `kleya` is not taken for a development build.
> 2. It downloads `SHA256SUMS` of that release over the same TLS client as [release verification](../../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1), at most `RELEASE_SUMS_BYTES_MAX` (65,536) bytes.
> 3. It takes the entries `<binary>-<target>` for `kleyad`, `kleya-noded`, `kleya`, `kleya-spaced` and `kleya-enroll-aws` on both Linux targets, and passes them as `release_artifacts` in `launch`, and in `setup-plan` if a backend builds something from them. No EC2 resource does, so S2 sends an empty list and a development build can set up. Each has the URL `https://dl.kleya.dev/releases/v<version>/<binary>-<target>` and its digest. A missing entry is `Io` (74).
>
> `[providers.<name>.artifacts]` has a table for `arm64` and one for `x86_64`. Each replaces the release for its architecture as a whole, and is meant for development builds. With both, `kleya` does not look for the release and passes no `release_artifacts`. A development build without either fails with `ConfigInvalid` (2), which says so, because a Node with a release binary would announce another revision and be refused. `kleya` checks this before it starts the plugin.

### `cli/specs/02-capability-lifecycle.md` → Decisions (Add)

> - *`kleya` resolves the digests.* **Not the plugin.** `kleya` already has the release client, and every provider gets the digests without one of its own.
> - *Trust in `SHA256SUMS`.* **The same as in `blake3.sum`: TLS to the release host.** The digests are as good as the update path and no better. Checking the Sigstore bundle would improve both and is a separate change.

### `nodes/specs/05-compute-provider-plugins.md` → Wire protocol (`node-provider/v1`) (Modify)

Current text:

> | `terminate` | Submits authoritative termination for `ProviderNodeId` | `ok` |

New text:

> | `terminate` | Submits authoritative termination for `ProviderNodeId` | `ok` |
> | `setup-plan` | Reads what exists and returns the `SetupPlan` for a `SetupSpec`. Changes nothing. An optional method: a provider without it answers `config-invalid` | `setup-plan` |
> | `setup-step` | Carries out one step of the plan that this process returned last. Checks the resource again first | `setup-step` |

### `nodes/specs/05-compute-provider-plugins.md` → Reference AWS provider (`kleya-node-aws`) (Modify)

Current text, in "Provider configuration":

> `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), and `install_ghostty_terminfo` (`true`).

New text:

> `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), `install_ghostty_terminfo` (`true`), and `account_id`, which pins the account. `enrollment_key_arn` and `instance_profile_arn` name resources that kleya did not make, for accounts in which an administrator creates them. Without them, the plugin uses those of [setup](#aws-resources).

Current text, in "Bootstrap & secret enrollment":

> KMS symmetric key check via `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).

New text:

> KMS symmetric key check) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context). The key and instance profile are those that the configuration names, or else those that [setup](#aws-resources) made. The plugin reads the tags of the key, the role and the instance profile before it hands one to an instance: a role of the same name from somebody else could give a Node rights that nobody meant it to have. If one does not exist or lacks kleya's tags, `enrollment-preflight` answers `config-invalid` with the `kleya node provider setup aws` command to run.

### `nodes/specs/05-compute-provider-plugins.md` → AWS resources (Add)

A new section after "Reference AWS provider":

> ## AWS resources
>
> `kleya-node-aws` creates resources through direct API calls. There is one setup for each account and region, shared by all operators of that account. Names are fixed, so every host finds them without a state file.
>
> `<hash>` is the first 12 hexadecimal digits of `BLAKE3("kleya setup v1" || account || region)`. `<grant>` is the same length of `BLAKE3(bucket || "/" || prefix)`. `<region>` is always the region of the Nodes, also in the name and tags of a bucket that lies in another one. IAM names contain the region because IAM is global.
>
> | Component | Resource | Name | Made for |
> |---|---|---|---|
> | Enrollment | KMS key, symmetric, rotation on | Found through the alias | `ec2` |
> | | KMS alias, made in the same step as the key | `alias/kleya-enroll` | `ec2` |
> | Node role | IAM role, trusted by EC2 | `kleya-node-<region>` | `ec2` |
> | | Inline policy `kleya-enroll` | On that role | `ec2` |
> | | Instance profile with that role alone | `kleya-node-<region>` | `ec2` |
> | Space storage | S3 bucket in `--space-region` | `kleya-spaces-<region>-<hash>` | `--space` |
> | Space access | Inline policy `kleya-space-<grant>` | On the Node role | `--space`, `--space-access` |
>
> Other backends add components of their own. The `kleya-service` security group belongs to a VPC, so the launch creates it, with the tags, in the call that makes it. Teardown deletes every group of that name with the tags. A group from an earlier version of kleya has none. The launch goes on using it if it admits nothing, and teardown names it as kept.
>
> **Which components.** `--backend` names the backends to set up and may be repeated. Without it, setup takes the configured `backend`. A backend that is already set up stays. `--space NAME` creates the bucket if it is missing and gives Nodes access to the prefix `NAME/`. `--space-access BUCKET/PREFIX` gives access to a bucket that exists already, in any region and from any source. `--space-region` defaults to the region of the Nodes. A bucket that exists is found without the flag, because the plugin asks S3 where it lies; a flag that names another region is a `conflict`. A second Node region that shares the Spaces of the first uses `--space-access` with its bucket. `--space` there would create a bucket of its own.
>
> ### Ownership
>
> Every resource that can carry tags gets `kleya:managed=true`, `kleya:setup=v1` and `kleya:region=<region>`, in the call that creates it. KMS, IAM, S3 and EC2 all accept tags there, so an interruption never leaves a resource whose owner is unknown.
>
> | Found under the name | Step |
> |---|---|
> | Nothing | `create` |
> | A resource with the three tags, as specified | `keep` |
> | A resource with the three tags that differs in a field that setup owns | `update`, naming the fields |
> | A resource without the tags, or with those of another region | `conflict`. The message gives the AWS CLI command that adds the tags and so hands the resource over |
> | A resource with a higher version in `kleya:setup` | `conflict`: a newer kleya made it, and this one must be updated |
> | A key with the tags that is disabled or scheduled for deletion | `update`: cancel the deletion, which leaves the key disabled, and enable it |
> | No alias, but a key with the tags | `update`: use the oldest such key that is enabled, or else the oldest of all, and create the alias |
> | The alias on a key without the tags | `conflict` |
> | An instance profile with another role in it | `conflict` |
> | A bucket name that belongs to another account | `conflict` |
>
> Setup compares and changes only the fields that it owns. Tags and policies that others added stay. Inline policies are owned through their role and their name. Every S3 call carries the expected bucket owner. Reads page to the end. An answer that cannot be read, or access that is denied, is an error and never counts as "nothing".
>
> ### Specified state
>
> - **Bucket:** all four public access blocks, `BucketOwnerEnforced`, default encryption `SSE-S3`, a bucket policy that denies requests without TLS, versioning on, and lifecycle rules that end unfinished multipart uploads after `MULTIPART_ABORT_DAYS` (7), and delete versions `SPACE_VERSION_DAYS` (14) after something replaced or deleted them, with the delete markers that remain. No rule expires a current object, because [Spaces relies on that](../../spaces/specs/03-sparse-storage-and-s3.md#assumptions-and-open-questions).
> - **Key policy:** the default one, which leaves access to IAM policies of the account.
> - **Trust policy of the Node role:** `sts:AssumeRole` for `ec2.amazonaws.com` alone, and in the partition `aws-cn` for `ec2.amazonaws.com.cn`.
> - **Partition:** ARNs take the partition from the caller's ARN.
>
> `kleya-enroll`, which lets an instance open only what was sealed for itself:
>
> ```json
> {
>   "Version": "2012-10-17",
>   "Statement": [{
>     "Effect": "Allow",
>     "Action": "kms:Decrypt",
>     "Resource": "<key-arn>",
>     "Condition": {
>       "Null": { "ec2:SourceInstanceArn": "false" },
>       "StringEquals": {
>         "kms:EncryptionContext:instance": "${ec2:SourceInstanceArn}",
>         "kms:EncryptionContext:purpose": "kleya/enroll/1"
>       }
>     }
>   }]
> }
> ```
>
> `kleya-space-<grant>`:
>
> ```json
> {
>   "Version": "2012-10-17",
>   "Statement": [
>     {
>       "Effect": "Allow",
>       "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
>       "Resource": "arn:<partition>:s3:::<bucket>/<prefix>/*"
>     },
>     {
>       "Effect": "Allow",
>       "Action": "s3:ListBucket",
>       "Resource": "arn:<partition>:s3:::<bucket>",
>       "Condition": { "StringLike": { "s3:prefix": ["<prefix>/*"] } }
>     }
>   ]
> }
> ```
>
> The role has at most `SPACE_GRANTS_MAX` (16) such policies. IAM allows 10,240 characters, without white space, for all inline policies of a role, and long names reach that earlier. The planner counts them, also those that others added, and answers `config-invalid` before anything changes. Bucket and prefix take only the characters of [`SpaceAccess`](canonical-types.schema.json), so neither can put a wildcard or a policy variable into a policy.
>
> **What a hostile Node can do.** All Nodes of a region share the role. Each can read, overwrite and delete the stored objects of every Space that the role reaches, also of one that is not attached to it. Without the keys of that Space it cannot read their content or forge a record, but it can make the Space unusable. In the bucket that setup made, the versions remain, because no policy of kleya allows `s3:DeleteObjectVersion` or a change of the bucket. An administrator can restore them for `SPACE_VERSION_DAYS`. For a bucket from elsewhere, `setup` says on stderr if versioning is off or cannot be read. The role reaches no other AWS service apart from `kms:Decrypt` on envelopes sealed for the calling instance.
>
> ### Applying and removing
>
> - **Order.** A resource is created after everything that it refers to, and deleted before it. IAM needs the role removed from the instance profile and its inline policies deleted first.
> - **Check again.** Before a step changes something, the plugin reads the resource again. If it is already as the step would leave it, the step answers `done`. If another action would now be needed, it answers `conflict` and changes nothing.
> - **Two operators at once.** `EntityAlreadyExists`, `AlreadyExistsException`, `BucketAlreadyOwnedByYou` and `OperationAborted` lead to a new reading and never to an error by themselves. If the alias turns out to exist after this process has created a key, the step reads where it points. If that is another key with the tags, the step schedules the deletion of its own key and takes that one. If it is its own key, because the other operator found it first, the step is done.
> - **IAM takes time.** A new role or profile can be unknown to other services for some seconds. Only the errors that say so are retried, for at most `IAM_PROPAGATION_SECONDS_MAX` (60). `launch` does the same for `Invalid IAM Instance Profile`. A step that waits longer fails and can be repeated.
> - **The first error counts.** A failure to clean up is reported beside it and does not replace it.
> - **The key.** `--delete-enrollment-key` schedules deletion after `KMS_DELETION_WINDOW_DAYS` (30) and then deletes the alias. It does so for every key with the three tags. Until then, `setup` can cancel it. A kept key costs about one US dollar a month, and teardown says so.
> - **The bucket.** With `--delete-space-bucket NAME`, teardown reads one page of the bucket. Any object, version, delete marker or unfinished upload makes the step a `conflict`. The policies that name the bucket go first, so that no Node keeps rights to a name that somebody else could take. An empty bucket is deleted with `DeleteBucket`, which S3 itself refuses if an object has arrived since.
> - **Security groups.** An instance that is still shutting down holds its group. `DependencyViolation` is therefore `pending`. If it lasts, the step fails, and the next teardown goes on from there.
> - **Things that others added.** A role with an attached managed policy, or in another instance profile, is a `conflict` in a teardown plan. Setup did not put them there.
> - **Resources already gone** count as deleted.
>
> ### Permissions of the operator
>
> Launching needs far less than setting up, so `docs/aws-setup.md` has a policy for each. The setup policy limits IAM to `role/kleya-*` and `instance-profile/kleya-*`, S3 to `kleya-*` buckets, and `iam:PassRole` to `role/kleya-*` with `iam:PassedToService`.
>
> **Setup is for administrators.** Whoever may create a role, write its policy and pass it to an instance can give an instance any right in the account. No limit on names changes that. The launch policy has none of these rights: it passes only `role/kleya-node-<region>`, only to EC2. Someone with it can start a Node under that role and so reach the same Spaces as any other Node.
>
> | Task | Actions |
> |---|---|
> | All | `sts:GetCallerIdentity` |
> | Launch, list and terminate on `ec2` | `ec2:DescribeImages`, `ec2:DescribeInstances`, `ec2:DescribeVpcs`, `ec2:DescribeSubnets`, `ec2:DescribeSecurityGroups`, `ec2:CreateSecurityGroup`, `ec2:RunInstances`, `ec2:CreateTags` with `ec2:CreateAction`, `ec2:TerminateInstances` with `aws:ResourceTag/kleya:managed`, `ssm:GetParameter` on the public AL2023 parameters, `iam:GetInstanceProfile`, `iam:GetRole`, `iam:PassRole`, `kms:DescribeKey`, `kms:ListResourceTags` and `kms:Encrypt` on the key, and once in an account `iam:CreateServiceLinkedRole` for `spot.amazonaws.com` |
> | Plan | `kms:DescribeKey`, `kms:ListKeys`, `kms:ListAliases`, `kms:ListResourceTags`, `kms:GetKeyRotationStatus`, `iam:GetRole`, `iam:GetRolePolicy`, `iam:ListRolePolicies`, `iam:ListAttachedRolePolicies`, `iam:ListInstanceProfilesForRole`, `iam:GetInstanceProfile`, `s3:ListBucket`, `s3:ListBucketVersions`, `s3:ListBucketMultipartUploads` and the `s3:GetBucket*`, `s3:GetEncryptionConfiguration`, `s3:GetLifecycleConfiguration` reads, `ec2:DescribeInstances`, `ec2:DescribeSecurityGroups` |
> | Apply | `kms:CreateKey`, `kms:CreateAlias`, `kms:EnableKeyRotation`, `kms:TagResource`, `kms:CancelKeyDeletion`, `kms:EnableKey`, `kms:ScheduleKeyDeletion` for a spare key, `iam:CreateRole`, `iam:TagRole`, `iam:UpdateAssumeRolePolicy`, `iam:PutRolePolicy`, `iam:CreateInstanceProfile`, `iam:TagInstanceProfile`, `iam:AddRoleToInstanceProfile`, `iam:PassRole`, `s3:CreateBucket`, `s3:TagResource`, `s3:PutBucketVersioning`, `s3:PutBucketPublicAccessBlock`, `s3:PutBucketOwnershipControls`, `s3:PutBucketPolicy`, `s3:PutEncryptionConfiguration`, `s3:PutLifecycleConfiguration` |
> | Remove | `iam:RemoveRoleFromInstanceProfile`, `iam:DeleteInstanceProfile`, `iam:DeleteRolePolicy`, `iam:DeleteRole`, `kms:DeleteAlias`, `kms:ScheduleKeyDeletion`, `s3:DeleteBucket`, `ec2:DeleteSecurityGroup` |

### `nodes/specs/05-compute-provider-plugins.md` → Decisions (Add)

> - *`kleya-node-aws` creates the bucket too.* **One plugin owns the whole graph.** The Node role must name the bucket, the MicroVM backend needs a bucket of its own, and `kleya` may not link the S3 SDK. `kleya-spaced` has that SDK, but would then need IAM or a second plan. The plugin never reads or writes an object of a Space.
> - *No state file.* **Names and tags say what exists.** A state file can be lost, can disagree with the account, and would have to be shared between operators.
> - *Tags before names.* **A resource without kleya's tags is never changed or deleted, whatever its name.** The operator can tag it and thereby hand it over.
> - *Versions in the Space bucket.* **On, for 14 days.** A Node can delete everything that the shared role reaches, and nothing else in this design brings it back. Fourteen days leave time to notice. What `kleya space gc` removes and what a lease replaces cost storage for that long.
> - *Direct API calls.* **No CloudFormation.** The graph has about ten resources. A stack would add its own failure states and another set of permissions.
> - *One Node role for a region.* **Not one for each Space or Node.** A role for each launch would put `iam:CreateRole`, and with it the whole account, in the hands of everyone who launches.
> - *Fixed names for resources, configured ARNs for others.* **The environment variables are gone.** Two ways to say the same thing are enough.

### `02-cli-surface.md` → Capability and update environment variables (Modify)

Current text:

> Provider-specific environment variables (such as AWS KMS enrollment ARNs or initial AL2023 bootstrap URLs) are documented and read exclusively by `kleya-node-aws` (see [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md)).

New text:

> Provider-specific environment variables (such as `KLEYA_AWS_ENDPOINT_URL`) are documented and read exclusively by `kleya-node-aws` (see [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md)).

### `02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya node provider <list [--json] | enable <provider> | disable <provider> | update [<provider>]>
> ```

New text:

> ```text
> kleya node provider <list [--json] | enable <provider> | disable <provider> | update [<provider>]>
> kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
>              [--space-access BUCKET/PREFIX]... [--account ID] [--dry-run] [--yes] [--json]
> kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]... [--delete-space-bucket NAME]
>              [--delete-enrollment-key] [--account ID] [--dry-run] [--yes] [--json]
> ```

### `03-configuration.md` → Canonical schema (Modify)

Current text:

> ```toml
> region = "eu-west-1"
> profile = "default"
> ```

New text:

> ```toml
> region = "eu-west-1"
> profile = "default"
> account_id = "111122223333"   # optional; every command refuses another account
> ```

### `05-bootstrap-rendering.md` → Override semantics (Modify)

Current text:

> from pinned `https://` or `s3://` URLs (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against pinned digests

New text:

> from the URLs of the launch request, which are those of [the release of `kleya`](cli/specs/02-capability-lifecycle.md#first-boot-digests) or `https://` or `s3://` URLs from `[providers.aws.artifacts]` (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against the digests that came with them

### `07-error-model.md` → Exit-code mapping (Add)

After the paragraph on updating binaries:

> `kleya node provider setup` and `teardown` use the existing categories. A plan or step with a conflict, an account that differs from the pinned one, `--yes` without a pinned account, no terminal without `--yes`, and a teardown while Nodes, or instances of others with their role, remain return `ConfigInvalid` (2). Declining the question returns `UserAborted` (10). A step that AWS refuses returns `PluginFailed` (70), also if earlier steps succeeded. A step that is not finished within its limit returns `NodeWaitTimeout` (6). SIGINT returns `Cancelled` (130). `0` means that everything in the plan is in place, or for `--dry-run` that a plan without conflicts could be made.

### `08-testing.md` → Regression coverage (Add)

> - Exercise setup and teardown against a fake AWS backend that rejects any call that the test does not expect: an empty account, a second run that changes nothing, two runs at once with every order of their calls to KMS, IAM and S3, two regions in one account, a failure after each step followed by a run that completes, each kind of conflict, a wrong account, a resource that changes between plan and step, and a teardown with Nodes, with a filled bucket and with a kept key.

### `11-credentials-and-sso.md` → Profile and region resolution (Modify)

Current text:

> AWS profile, region, STS account verification, and KMS enrollment ARN checks (`KLEYA_AWS_ENROLLMENT_KEY_ARN`, `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`) for compute provisioning live exclusively

New text:

> AWS profile, region, STS account verification, and the checks of the enrollment key and instance profile for compute provisioning live exclusively

### `00-overview.md` → Non-goals (Modify)

Current text:

> - Multi-region orchestration in a single command — one region per invocation.

New text:

> - Multi-region orchestration in a single command — one region per invocation. `kleya node provider setup` can place the Space bucket in a second region.

### `architecture-principles.md` → Dependency graph (Modify)

Current text:

> 4. `kleya-node-aws` isolates AWS EC2/SSM/IAM/KMS provisioning and AL2023 bootstrap rendering as an out-of-process `node-provider/v1` plugin;

New text:

> 4. `kleya-node-aws` isolates AWS EC2/SSM/IAM/KMS/S3 provisioning and AL2023 bootstrap rendering as an out-of-process `node-provider/v1` plugin. Its use of S3 is limited to creating, configuring and deleting buckets and to objects of its own, never those of a Space;

### `docs/nodes.md` → Binaries on first boot (Add)

S3 has applied this block. S1 brought the section, which named the table for binaries of your own but not how to fill it. After its list of rules for URLs:

> **From a build to a Node.** Commit first. A build with uncommitted changes names its commit with `-dirty`, which does not say what is in it.
>
> 1. On your workstation, build and install `kleya`, `kleyad`, `kleya-node-aws` and, for Spaces, `kleya-spaced` [from the source](getting-started.md#build-from-source) at that commit. `kleya daemon stop` ends the old `kleyad`; the next command starts the new one.
> 2. Give Nodes a place to read the binaries from: `kleya node provider setup aws --space-access my-bucket/kleya-dev`.
> 3. Check out the same commit on Linux, with the architecture of the Node and glibc 2.34 or older. A Node that you already have will do. There, with credentials that may write to the bucket:
>
>    ```bash
>    cargo build --release --locked
>    base=s3://my-bucket/kleya-dev/$(git rev-parse HEAD)
>    echo '[providers.aws.artifacts.arm64]'
>    for b in kleyad kleya-noded kleya kleya-enroll-aws kleya-spaced; do
>      aws s3 cp --only-show-errors "target/release/$b" "$base/$b" || break
>      sum=$(sha256sum < "target/release/$b" | cut -d' ' -f1)
>      echo "$b = { url = \"$base/$b\", sha256 = \"$sum\" }"
>    done
>    ```
>
> 4. For an `x86_64` Node, write `x86_64` for `arm64`. Put the six lines that this prints into `~/.config/kleya/config.toml` in place of an earlier table, and run `kleya launch --name dev`.
>
> Repeat all steps but the second for another commit. A running Node gets a new `kleyad` and `kleya-noded` with [`kleya node update`](cli-reference.md#kleya-node-update), without a bucket. That does not replace `kleya` and `kleya-spaced` on the Node, so changes to these need a new one. Remove the table when you go back to a release.

The pull request that adds this section also links to it from [`docs/e2e-aws.md`](../../docs/e2e-aws.md).

---

## Type changes

Target: `nodes/specs/canonical-types.schema.json`. `NodeLaunchSpec` also gains `release_artifacts`; its full new form is in [the backends change](2026-12-26-aws_compute_backends.md#type-changes), which adds more fields to it. `NodeProviderRequest` and `NodeProviderResponse` each gain the two members below.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$defs": {
    "ReleaseArtifact": {
      "type": "object",
      "description": "A binary of the release of kleya that a Node downloads on first boot.",
      "additionalProperties": false,
      "required": ["binary", "target", "url", "sha256"],
      "properties": {
        "binary": { "type": "string", "pattern": "^kleya[a-z-]{0,31}$" },
        "target": { "enum": ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"] },
        "url": { "type": "string", "pattern": "^https://", "maxLength": 2048 },
        "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$" }
      }
    },
    "BucketName": { "type": "string", "pattern": "^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$" },
    "SpaceAccess": {
      "type": "object",
      "additionalProperties": false,
      "required": ["bucket", "prefix"],
      "properties": {
        "bucket": { "$ref": "#/$defs/BucketName" },
        "prefix": { "type": "string", "pattern": "^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$", "maxLength": 256 }
      }
    },
    "SetupSpec": {
      "type": "object",
      "additionalProperties": false,
      "required": ["direction", "backends", "spaces", "space_access", "release_artifacts", "delete_enrollment_key"],
      "properties": {
        "direction": { "enum": ["setup", "teardown"] },
        "account": { "type": ["string", "null"], "minLength": 1, "description": "Pinned provider account." },
        "backends": {
          "type": "array",
          "maxItems": 8,
          "uniqueItems": true,
          "description": "Empty selects the configured backend.",
          "items": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$" }
        },
        "spaces": {
          "type": "array",
          "maxItems": 16,
          "uniqueItems": true,
          "items": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" }
        },
        "space_region": { "type": ["string", "null"], "minLength": 1 },
        "space_access": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/SpaceAccess" } },
        "release_artifacts": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/ReleaseArtifact" } },
        "delete_space_bucket": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BucketName" }] },
        "delete_enrollment_key": { "type": "boolean" }
      },
      "if": { "properties": { "direction": { "const": "setup" } } },
      "then": {
        "properties": {
          "delete_space_bucket": { "type": "null" },
          "delete_enrollment_key": { "const": false }
        }
      },
      "else": { "properties": { "spaces": { "maxItems": 0 }, "space_region": { "type": "null" } } }
    },
    "SetupStep": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "action", "resource", "name", "detail"],
      "properties": {
        "id": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,63}$" },
        "action": { "enum": ["create", "update", "keep", "delete", "conflict"] },
        "resource": { "type": "string", "minLength": 1, "maxLength": 64 },
        "name": { "type": "string", "minLength": 1, "maxLength": 256 },
        "detail": { "type": "string", "maxLength": 512, "description": "What changes, why it conflicts, or what keeping it costs." }
      }
    },
    "SetupPlan": {
      "type": "object",
      "additionalProperties": false,
      "required": ["scope", "caller", "steps", "next"],
      "properties": {
        "scope": { "type": "string", "minLength": 1 },
        "caller": { "type": "string", "minLength": 1, "maxLength": 2048 },
        "steps": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/SetupStep" } },
        "next": { "type": "array", "maxItems": 16, "items": { "type": "string", "maxLength": 512 } }
      }
    },
    "SetupStepOutcome": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "state"],
      "properties": {
        "id": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,63}$" },
        "state": { "enum": ["done", "pending", "failed", "not-started"] },
        "detail": { "type": ["string", "null"], "maxLength": 512 }
      }
    },
    "SetupReport": {
      "description": "The data of kleya node provider setup|teardown --json.",
      "type": "object",
      "additionalProperties": false,
      "required": ["direction", "dry_run", "result", "plan", "outcomes"],
      "properties": {
        "direction": { "enum": ["setup", "teardown"] },
        "dry_run": { "type": "boolean" },
        "result": { "enum": ["planned", "done", "conflict", "declined", "failed", "cancelled"] },
        "plan": { "$ref": "#/$defs/SetupPlan" },
        "outcomes": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/SetupStepOutcome" } }
      }
    },
    "SetupPlanRequest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "protocol", "kind", "spec", "provider_config"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "protocol": { "const": "node-provider/v1" },
        "kind": { "const": "setup-plan" },
        "spec": { "$ref": "#/$defs/SetupSpec" },
        "provider_config": { "type": "object" }
      }
    },
    "SetupStepRequest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "protocol", "kind", "step"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "protocol": { "const": "node-provider/v1" },
        "kind": { "const": "setup-step" },
        "step": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,63}$" }
      }
    },
    "SetupPlanResponse": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "kind", "plan"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "kind": { "const": "setup-plan" },
        "plan": { "$ref": "#/$defs/SetupPlan" }
      }
    },
    "SetupStepResponse": {
      "type": "object",
      "additionalProperties": false,
      "required": ["id", "kind", "outcome"],
      "properties": {
        "id": { "type": "integer", "minimum": 1 },
        "kind": { "const": "setup-step" },
        "outcome": { "$ref": "#/$defs/SetupStepOutcome" }
      }
    }
  }
}
```

`ProviderErrorCode` gains `conflict`, which the plugin answers when a step no longer matches its plan. `kleya` maps it to `ConfigInvalid` (2). In `SetupReport.outcomes` that step is `failed`.

---

## Implementation notes

**Limits.** `crates/kleya-core/src/limits.rs` has those that `kleya` and the plugin share; `crates/kleya-node-aws/src/limits.rs` is new and has the rest.

| Constant | Value | Where |
|---|---|---|
| `SETUP_STEPS_MAX` | 64 | `kleya-core` |
| `SETUP_STEP_POLL_SECONDS` | 5 | `kleya-core` |
| `SETUP_STEP_WAIT_SECONDS_MAX` | 1,800 | `kleya-core` |
| `RELEASE_SUMS_BYTES_MAX` | 65,536 | `kleya-core` |
| `SPACE_GRANTS_MAX` | 16 | `kleya-core` |
| `IAM_PROPAGATION_SECONDS_MAX` | 60 | `kleya-node-aws` |
| `SECURITY_GROUP_VISIBLE_SECONDS_MAX` | 30 | `kleya-node-aws` |
| `KMS_KEYS_MAX` | 100,000 | `kleya-node-aws` |
| `KMS_DELETION_WINDOW_DAYS` | 30 | `kleya-node-aws` |
| `MULTIPART_ABORT_DAYS` | 7 | `kleya-node-aws` |
| `SPACE_VERSION_DAYS` | 14 | `kleya-node-aws` |
| `VERSIONING_PROPAGATION_MINUTES` | 15 | `kleya-node-aws` |
| `ROLE_INLINE_POLICY_CHARS_MAX` | 10,240 | `kleya-node-aws` |

A plan of 64 steps at the maximum length of each string would exceed `FRAME_MAX` (65,536). The plugin measures the encoded plan and shortens `detail`, never `name`.

**Shape of the plugin code.** The planner in `setup/plan.rs` is pure: it takes everything that was read, and returns one verdict for each component. Before a step acts, `setup.rs` reads everything again, plans again, and compares the two verdicts. There is no trait for resources: the steps have too little in common. All tests of ownership and order run on the planner without AWS. `setup/{kms,iam}.rs` hold the calls, and S3 adds `setup/s3.rs`. The backends add files beside them.

**AWS details.**

- `CreateBucket` takes no `LocationConstraint` in `us-east-1`. There it answers a second call by the owner with success, not with `BucketAlreadyOwnedByYou`. A new reading of the tags therefore follows every `CreateBucket`. `BucketAlreadyExists` is a conflict.
- `CreateBucket` takes tags in `CreateBucketConfiguration`, which needs `s3:TagResource`. `aws-sdk-s3` 1.165 has the field.
- `CreateKey` has no client token. If the reply is lost, the next run would create a second key. The plugin therefore reads `ListKeys` and the tags of each key before it creates one. A key that it may not read is not kleya's, and is the one exception to the rule on denied access. It creates the alias in the same step.
- `CancelKeyDeletion` leaves the key `Disabled`, so `EnableKey` follows.
- Bucket calls go to a client of the bucket's region.

**Cancellation.** The plugin handles `cancel` during a wait for IAM as it does during `wait-running`.

**What goes away.** `KLEYA_AWS_ENROLLMENT_KEY_ARN`, `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`, and every documented block of copied digests. There is no compatibility path.

### Pull requests

| PR | Content | Needs | Test without AWS |
|---|---|---|---|
| S1 | Digests: `release_artifacts`, resolve `SHA256SUMS`, use it in `render_node_bootstrap` | — | Local release server, as the tests of `kleya update` have, bootstrap snapshots |
| S2 | `setup` for EC2: `SetupSpec`, `SetupPlan`, the two methods, `kleya node provider setup`, planner, KMS and IAM, tags on the security group, account pin, lookup in `enrollment-preflight`, end of the variables | — | Fake plugin binary: plan, conflict, decline, pending, failure, SIGINT, JSON. Planner tests, fake backend, Floci |
| S3 | Bucket and Space access | S2 | Planner tests, fake backend, Floci |
| S4 | `kleya node provider teardown` | S3 | Fake backend, Floci |

S1 and S2 can start at once. Each is of use to EC2 Nodes alone, and none waits for the backends change, whose Fargate and MicroVM parts add components to the planner after S2. Each PR brings its part of the documentation, the skill and the evals, and applies the blocks above that it implements to the canonical pages.

**Applied.** S1 has applied its parts of the blocks above to the canonical pages: "First-boot digests" and its two decisions, the "Override semantics" of the bootstrap, and `ReleaseArtifact` and `release_artifacts` in the schema. `setup-plan` is not named there yet. The "Current text" of those blocks is therefore out of date.

S2 has applied its parts to the canonical pages: the command tree, the wire protocol, "AWS resources" for the four EC2 resources, the pinned account, the exit codes, the tests, and all types except `ReleaseArtifact`, which was there. S3 has added the bucket, Space access, the `--space*` flags and their limits. S4 has added everything about teardown. These rules were settled while S2 was built and reviewed:

- `enrollment_key_arn` and `instance_profile_arn` are set together or not at all, because the role in the profile must be allowed to use that key.
- `CreateKey` is not repeated by the SDK. A second key after a lost reply would cost money and nobody would know of it.
- An instance profile that has kleya's tags and no role yet is still the `create` step that was shown, and the step goes on with it.
- `ConcurrentModification`, with which IAM refuses one of two calls at the same moment, leads to a new reading, as `EntityAlreadyExists` does.
- The `conflict` on a resource of a newer kleya has no command that adds the tags. Commands in messages name the profile of the operator.
- The right to `kms:ScheduleKeyDeletion` depends on the window of 30 days and not on a tag, because KMS can take five minutes to apply a condition on the tags of a new key.

These were settled while S3 was built:

- S3 answers `403` both for a bucket of another account and for a missing right, so either is the `conflict` of "a bucket name that belongs to another account", and its text names both.
- The tags of a bucket are read with `s3:GetBucketTagging`. `s3:ListTagsForResource` belongs to another API and is not needed. The command that hands a bucket over is `aws s3control tag-resource`, because `put-bucket-tagging` deletes every tag that it does not name.
- The bucket policy and the lifecycle rules exist only as a whole. Setup owns one statement and two rules in them, by name, and writes the others back.
- A lifecycle rule of others that would delete, archive or no longer restore objects of a Space in the plan is a `conflict`.
- `--space-access` to a bucket that does not exist is a `conflict`.
- `--space-region` without `--space` is `config-invalid`.
- Nothing in S3 is read without `--space` or `--space-access`, so EC2 alone needs no right in S3.
- An `update` of the bucket goes on if only some of the settings that were shown are still missing.
- Access to a bucket from elsewhere is a `conflict` if S3 no longer says about it what it said for the plan.
- After versioning was turned on, the plan says to wait 15 minutes before the first `kleya space init`, because S3 can answer `404` for new objects until then.

These were settled while S4 was built:

- In a teardown, a resource without kleya's tags is `keep` and not `conflict`. A conflict would block the removal of the rest, and the way out that a setup offers, to add the tags, would delete a resource of somebody else. A newer version stays a `conflict`. A bucket that `--delete-space-bucket` names and that is not kleya's is one too.
- An inline policy of others on the role is a `conflict`, as an attached managed one is. So is a `kleya-space-…` policy whose text no longer gives the access that its name stands for.
- A spot request that can still start a Node stops a teardown as a Node does, also a persistent one whose instance is terminated. This needs `ec2:DescribeSpotInstanceRequests`, which the launch policy has already.
- Each step asks for Nodes again, and not only the plan.
- An instance without kleya's tag that uses the instance profile of the Nodes stops a teardown too, in every state but `terminated`, and at each step: it would lose its role. The plugin finds it with the filter `iam-instance-profile.arn` of `ec2:DescribeInstances`, which also covers a profile that an instance got after its launch, and needs no further permission. EC2 selects these instances by the ARN of the profile, so a region with many others costs nothing more, and the list is read to its last page. A teardown does not look for instances in other regions, or for launch templates, Auto Scaling groups and spot requests of others that name the profile.
- `--delete-space-bucket` with any other name than that of the setup is `config-invalid`.
- A key with the tags that is not of the kind that a setup makes is kept.
- `kleya` refuses a plan with actions of the other direction.
- `teardown` prints the setup that brings everything back. It leaves out and names what a setup would refuse, which is access to a bucket that does not exist. It is printed also if the answer to a first step was lost.
- `iam:ListAttachedRolePolicies` and `iam:ListInstanceProfilesForRole` are needed for a teardown only.

### Tests

- **Planner:** each row of the ownership table, the order of creation and deletion.
- **Boundaries:** one below, exactly at and one above `SPACE_GRANTS_MAX`, `SETUP_STEPS_MAX`, `ROLE_INLINE_POLICY_CHARS_MAX`, `RELEASE_SUMS_BYTES_MAX`, and the lengths of a bucket name (3 and 63) and a prefix (256). The two waits, `SETUP_STEP_WAIT_SECONDS_MAX` and `IAM_PROPAGATION_SECONDS_MAX`, run on a paused clock.
- **Names:** a bucket or prefix with `*`, `?`, `${` or a quotation mark is refused before the plugin starts.
- **Policies:** snapshots of each document for the partitions `aws`, `aws-cn` and `aws-us-gov`.
- **Fake backend:** the cases listed for `08-testing.md`.
- **Floci:** set up, set up again, launch with `--enrollment secret`, tear down. Whether the pinned image supports the IAM, KMS and S3 calls used here is unchecked. A call that it lacks stays with the fake backend.
- **Live, opt-in**, in `docs/e2e-aws.md`: set up an empty region with the bucket in another, launch, attach a Space, write, read a file that does not exist, terminate, tear down, and look for anything left with `resourcegroupstaggingapi get-resources --tag-filters Key=kleya:managed`. IAM roles do not appear there and are listed by name.

---

## Merge plan

1. Apply each block under Proposed changes to its canonical page, and set the date of each page.
2. Fold the `$defs` into `nodes/specs/canonical-types.schema.json`, add the request and response members to the `oneOf` of `NodeProviderRequest` and `NodeProviderResponse`, add `conflict` to the error codes, and mirror `SetupReport` as a `data` payload of `CliEnvelope`.
3. No page is created under `.specs/`.
4. Set the status of this document to `Merged` with the date, move it to `.specs/changes/merged/`, and add one `../` to its links.
5. In [`.specs/README.md`](../README.md), move its entry from Proposed to Merged.

---

## Assumptions and open questions

**Assumptions**

- The operator who runs `setup` may create IAM roles. Where that is not allowed, an administrator runs it, or creates the resources and gives the two ARNs.
- `SHA256SUMS` is an asset of the GitHub release, and the same file as on `dl.kleya.dev`. It lists the raw Linux executables, as the release workflow writes it today.
- No other program uses the names `kleya-*` in the account.
- With the condition on `s3:prefix`, a Node still gets `404` and not `403` for an object that does not exist. S3 answers `404` only to callers with `s3:ListBucket`, AWS does not say how it evaluates the condition there, and `kleya-spaced` takes only `404` for "missing". It was checked on 2026-12-27 with the role of a real Node, whose condition is `StringLike` with `kleya` and `kleya/*`: `GetObject` and `HeadObject` of a missing object below `kleya/` answer `NoSuchKey` and `404`, and outside the prefix `403`. The policy therefore needs no `StringLikeIfExists`. [The live run](../../docs/e2e-aws.md#storage-for-spaces) repeats the check.
- `BLAKE3` of an account ID is not secret. The bucket name lets someone who already guesses the account confirm it, which AWS does not treat as a secret either.

**Decisions**

- *Two change specs.* **Setup and compute backends are separate.** Setup is of use to EC2 Nodes at once and can ship first. The backends only add components to its graph.
- *`node provider setup`, not `kleya setup`.* **It belongs to a provider.** Another provider can offer the same command with its own resources.
- *Fail forward.* **No rollback of finished steps.** Undoing creates further ways to fail, and a second run completes the work.
- *Config file.* **`setup` does not write one.** It prints the lines for `[providers.aws]`. Editing a file that can have four formats and comments would need more code than it saves typing, and nothing in it is required.
- *Setup rights are administrator rights.* **Said plainly, not hidden behind name patterns.** A permissions boundary on every role would narrow them, but the administrator would have to create the boundary by hand first, which is the work that setup takes over.
- *Bucket access by prefix.* **Each Space has its own statement.** The role then reaches only what the operator named.

**Open questions**

- Should `launch --space` check that the Node role reaches the bucket and prefix of the Space before it starts a Node? Recommended: yes, as a follow-up. Without it, a missing grant shows only when the Space is attached, minutes later.
- Should each Space have its own role, so that a Node cannot delete objects of a Space that is not attached to it? Recommended: not now. It needs a role for each combination of Spaces, or session credentials that `kleya` mints for each grant, which `ScopedS3Credentials` already has a place for.
- Should buckets use the account regional namespace of S3? Nobody else could then take the name first, which today makes setup answer `conflict`. But the name would contain the account ID, and bucket names appear in configuration files, logs and bug reports. Recommended: no.
- Should `setup` verify the Sigstore bundle of `SHA256SUMS`? Recommended: treat it together with `blake3.sum` in a change of its own.
