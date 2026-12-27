# AWS Setup

`kleya launch` pairs a new EC2 Node by itself if your AWS account has a KMS key and an IAM role for that. One command makes them:

```bash
kleya node provider enable aws        # once on each workstation
kleya --region eu-west-1 --profile admin node provider setup aws
```

It shows a plan and asks before it changes anything. Run it once for each account and region. Everybody who launches there uses the same resources.

## What it makes

| Resource | Name | Purpose |
|---|---|---|
| KMS key with yearly rotation | `alias/kleya-enroll` | Seals the secret that pairs a new Node |
| IAM role, for EC2 alone | `kleya-node-<region>` | The role of every Node |
| Policy on that role | `kleya-enroll` | Lets a Node open only what was sealed for itself |
| Instance profile | `kleya-node-<region>` | Gives the role to an instance |
| With `--space`: an S3 bucket | `kleya-spaces-<region>-<hash>` | Stores your [Spaces](spaces.md) |
| With `--space` or `--space-access`: a policy on the role for each | `kleya-space-<hash>` | Lets every Node of the region use one prefix of one bucket |

The key costs about 1 US dollar a month, also while no Node runs. Each of its first two yearly rotations adds another dollar a month. IAM is free.

Each resource has the tags `kleya:managed=true`, `kleya:setup=v1` and `kleya:region=<region>`. The security group `kleya-service` is made by the first launch in a VPC.

## Storage for Spaces

```bash
kleya --region eu-west-1 node provider setup aws --space work
```

This makes the bucket if it is missing, and gives every Node of the region access to the prefix `work/` in it. Running Nodes get it too, usually within a minute. At the end it prints the command that makes the Space:

```bash
kleya space init work --bucket kleya-spaces-eu-west-1-<hash> --prefix work --region eu-west-1
```

`kleya space` commands do not use `--profile`. Set `AWS_PROFILE` for them. After the bucket was made, wait 15 minutes before you make the Space: S3 can take that long to [turn versioning on](https://docs.aws.amazon.com/AmazonS3/latest/userguide/manage-versioning-examples.html) everywhere, and until then it can say that a new object does not exist. The setup reminds you.

- **More Spaces** share the bucket. Repeat `--space`, or run the command again with another name. A region can have 16.
- **Another region for the bucket:** add `--space-region us-east-1` when it is made. A bucket cannot move later.
- **A bucket that you have already**, in any region: `--space-access my-bucket/team/work` gives access to that prefix and changes nothing in the bucket. Use it also for a second region of Nodes that shares the Spaces of the first, with the bucket of the first.

The bucket is private and encrypted, and refuses requests without TLS. It costs what it stores.

**What a Node can do.** All Nodes of a region share one role. Each can read, replace and delete the stored objects of every Space that this role reaches, also of a Space that is not attached to it. It cannot read their content without the keys of that Space, but it can make the Space unusable. The bucket therefore keeps what was replaced or deleted for 14 days, and no Node can delete these versions. An administrator can [restore them](https://docs.aws.amazon.com/AmazonS3/latest/userguide/RestoringPreviousVersions.html). They cost storage for that time. For a bucket of your own, the plan says if versioning is off.

If somebody else already has a bucket of that name, the plan has a `conflict` and nothing changes. Make a bucket yourself and use `--space-access`.

## Look first

`--dry-run` prints the plan and changes nothing:

```text
$ kleya --region eu-west-1 node provider setup aws --dry-run
setup of provider 'aws' in 111122223333/eu-west-1, as arn:aws:iam::111122223333:user/admin
  create  kms-key               alias/kleya-enroll                 a symmetric key with yearly rotation, …
  create  iam-role              kleya-node-eu-west-1               the role of every Node, for EC2 alone
  create  iam-role-policy       kleya-node-eu-west-1/kleya-enroll  allows kms:Decrypt with the enrollment key, …
  create  iam-instance-profile  kleya-node-eu-west-1               gives the role kleya-node-eu-west-1 to an instance
```

| Action | Meaning |
|---|---|
| `create` | It does not exist |
| `update` | Kleya made it, and it has changed since. The line says what will change |
| `keep` | Nothing to do |
| `conflict` | Something of that name is not Kleya's. Nothing at all is changed, and the command exits `2` |

A `conflict` line on something in your account has the command that hands the resource over to Kleya. Run that only if nothing else uses the resource. Kleya then changes its settings to its own.

## Pin the account

Put the account into your configuration, and every `kleya` command for AWS refuses to work in another one:

```toml
default_provider = "aws"

[providers.aws]
region = "eu-west-1"
account_id = "111122223333"
```

At its end, a setup prints these lines and names the configuration file that `kleya` uses, also if that comes from `--config` or `KLEYA_CONFIG`. `--account 111122223333` pins the account for one setup.

## In a script

```bash
kleya --region eu-west-1 node provider setup aws --account 111122223333 --yes --json
```

`--yes` needs the account, from the option or the configuration. `--json` prints the plan and the outcome of each step, also after a failure. See the [CLI reference](cli-reference.md#kleya-node-provider-setup).

## If it stops part way

What was made stays, and the message names it. Run the same command again: it plans from what exists and does the rest. Two people may run it at the same time.

The key is the one resource that a repeated setup may not find. If you interrupt a setup, or it fails, while somebody else sets up the same region, your new key can be left over and cost money. The message then names the key and the command that gives it up.

## Permissions

Whoever sets up can write IAM policies and pass roles, and so can do anything in the account. Let an administrator do it. Launching needs much less.

Replace `ACCOUNT` and `REGION` in each policy. `REGION` is that of the Nodes.

### To set up

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["sts:GetCallerIdentity", "kms:CreateKey", "kms:TagResource", "kms:ListKeys"],
      "Resource": "*"
    },
    {
      "Effect": "Allow",
      "Action": [
        "kms:DescribeKey",
        "kms:ListResourceTags",
        "kms:GetKeyRotationStatus",
        "kms:EnableKeyRotation",
        "kms:CreateAlias"
      ],
      "Resource": [
        "arn:aws:kms:REGION:ACCOUNT:key/*",
        "arn:aws:kms:REGION:ACCOUNT:alias/kleya-enroll"
      ]
    },
    {
      "Effect": "Allow",
      "Action": ["kms:EnableKey", "kms:CancelKeyDeletion"],
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/*",
      "Condition": { "StringEquals": { "aws:ResourceTag/kleya:managed": "true" } }
    },
    {
      "Effect": "Allow",
      "Action": "kms:ScheduleKeyDeletion",
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/*",
      "Condition": { "NumericEquals": { "kms:ScheduleKeyDeletionPendingWindowInDays": "30" } }
    },
    {
      "Effect": "Allow",
      "Action": [
        "iam:GetRole",
        "iam:GetRolePolicy",
        "iam:ListRolePolicies",
        "iam:CreateRole",
        "iam:TagRole",
        "iam:UpdateAssumeRolePolicy",
        "iam:PutRolePolicy",
        "iam:GetInstanceProfile",
        "iam:CreateInstanceProfile",
        "iam:TagInstanceProfile",
        "iam:AddRoleToInstanceProfile"
      ],
      "Resource": [
        "arn:aws:iam::ACCOUNT:role/kleya-*",
        "arn:aws:iam::ACCOUNT:instance-profile/kleya-*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "iam:PassRole",
      "Resource": "arn:aws:iam::ACCOUNT:role/kleya-*",
      "Condition": { "StringEquals": { "iam:PassedToService": "ec2.amazonaws.com" } }
    },
    {
      "Effect": "Allow",
      "Action": [
        "s3:CreateBucket",
        "s3:TagResource",
        "s3:ListBucket",
        "s3:GetBucketTagging",
        "s3:GetBucketPublicAccessBlock",
        "s3:PutBucketPublicAccessBlock",
        "s3:GetBucketOwnershipControls",
        "s3:PutBucketOwnershipControls",
        "s3:GetBucketPolicy",
        "s3:PutBucketPolicy",
        "s3:GetEncryptionConfiguration",
        "s3:PutEncryptionConfiguration",
        "s3:GetBucketVersioning",
        "s3:PutBucketVersioning",
        "s3:GetLifecycleConfiguration",
        "s3:PutLifecycleConfiguration"
      ],
      "Resource": "arn:aws:s3:::kleya-spaces-*"
    }
  ]
}
```

The last statement is only for `--space`. For `--space-access`, also allow `s3:ListBucket` and `s3:GetBucketVersioning` on that bucket, so that the plan can say whether it keeps versions. Without them it says that it cannot tell.

If two people set up at the same moment, the slower one gives up the spare key that it has just made. KMS can take [five minutes](https://docs.aws.amazon.com/kms/latest/developerguide/tag-authorization.html) to apply a condition on the tags of a new key, so that right depends on the 30 days of the deletion instead.

### To tear down

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity",
        "ec2:DescribeInstances",
        "ec2:DescribeSpotInstanceRequests",
        "ec2:DescribeSecurityGroups",
        "kms:ListKeys"
      ],
      "Resource": "*"
    },
    {
      "Effect": "Allow",
      "Action": "ec2:DeleteSecurityGroup",
      "Resource": "arn:aws:ec2:REGION:ACCOUNT:security-group/*",
      "Condition": { "StringEquals": { "aws:ResourceTag/kleya:managed": "true" } }
    },
    {
      "Effect": "Allow",
      "Action": [
        "iam:GetRole",
        "iam:GetRolePolicy",
        "iam:ListRolePolicies",
        "iam:ListAttachedRolePolicies",
        "iam:ListInstanceProfilesForRole",
        "iam:GetInstanceProfile",
        "iam:RemoveRoleFromInstanceProfile",
        "iam:DeleteInstanceProfile",
        "iam:DeleteRolePolicy",
        "iam:DeleteRole"
      ],
      "Resource": [
        "arn:aws:iam::ACCOUNT:role/kleya-node-REGION",
        "arn:aws:iam::ACCOUNT:instance-profile/kleya-node-REGION"
      ]
    },
    {
      "Effect": "Allow",
      "Action": ["kms:DescribeKey", "kms:ListResourceTags", "kms:DeleteAlias"],
      "Resource": [
        "arn:aws:kms:REGION:ACCOUNT:key/*",
        "arn:aws:kms:REGION:ACCOUNT:alias/kleya-enroll"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "kms:ScheduleKeyDeletion",
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/*",
      "Condition": {
        "StringEquals": { "aws:ResourceTag/kleya:managed": "true" },
        "NumericEquals": { "kms:ScheduleKeyDeletionPendingWindowInDays": "30" }
      }
    },
    {
      "Effect": "Allow",
      "Action": [
        "s3:ListBucket",
        "s3:GetBucketTagging",
        "s3:ListBucketVersions",
        "s3:ListBucketMultipartUploads",
        "s3:DeleteBucket"
      ],
      "Resource": "arn:aws:s3:::kleya-spaces-REGION-*"
    }
  ]
}
```

Leave out `kms:DeleteAlias`, `kms:ScheduleKeyDeletion` and `s3:DeleteBucket` for somebody who may not delete the key or the bucket.

### To launch, list and terminate

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity",
        "ec2:DescribeImages",
        "ec2:DescribeInstances",
        "ec2:DescribeVpcs",
        "ec2:DescribeSubnets",
        "ec2:DescribeSecurityGroups",
        "ec2:DescribeSpotInstanceRequests",
        "ec2:RunInstances",
        "ec2:CreateSecurityGroup"
      ],
      "Resource": "*"
    },
    {
      "Effect": "Allow",
      "Action": "ec2:CreateTags",
      "Resource": [
        "arn:aws:ec2:REGION:ACCOUNT:instance/*",
        "arn:aws:ec2:REGION:ACCOUNT:volume/*",
        "arn:aws:ec2:REGION:ACCOUNT:network-interface/*",
        "arn:aws:ec2:REGION:ACCOUNT:spot-instances-request/*",
        "arn:aws:ec2:REGION:ACCOUNT:security-group/*"
      ],
      "Condition": {
        "StringEquals": { "ec2:CreateAction": ["RunInstances", "CreateSecurityGroup"] }
      }
    },
    {
      "Effect": "Allow",
      "Action": ["ec2:TerminateInstances", "ec2:CancelSpotInstanceRequests"],
      "Resource": "*",
      "Condition": { "StringEquals": { "aws:ResourceTag/kleya:managed": "true" } }
    },
    {
      "Effect": "Allow",
      "Action": "ssm:GetParameter",
      "Resource": "arn:aws:ssm:REGION::parameter/aws/service/ami-amazon-linux-latest/*"
    },
    {
      "Effect": "Allow",
      "Action": ["iam:GetRole", "iam:GetInstanceProfile"],
      "Resource": [
        "arn:aws:iam::ACCOUNT:role/kleya-node-REGION",
        "arn:aws:iam::ACCOUNT:instance-profile/kleya-node-REGION"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "iam:PassRole",
      "Resource": "arn:aws:iam::ACCOUNT:role/kleya-node-REGION",
      "Condition": { "StringEquals": { "iam:PassedToService": "ec2.amazonaws.com" } }
    },
    {
      "Effect": "Allow",
      "Action": ["kms:DescribeKey", "kms:ListResourceTags", "kms:Encrypt"],
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/*",
      "Condition": { "StringEquals": { "aws:ResourceTag/kleya:managed": "true" } }
    }
  ]
}
```

For the same reason, a launch with this policy can fail with `AccessDenied` from KMS in the first five minutes after a setup. Wait, and launch again.

The first spot instance in an account also needs `iam:CreateServiceLinkedRole` for `spot.amazonaws.com`.

In the China and GovCloud partitions, replace `arn:aws:` with `arn:aws-cn:` or `arn:aws-us-gov:`. In China, also give `iam:PassedToService` both names of EC2: `["ec2.amazonaws.com", "ec2.amazonaws.com.cn"]`.

### Who may write the tags

The tags say what is Kleya's. A setup and a launch use a key, role, instance profile and bucket with these names and tags, whoever made them, and do not look at the policy of the key or at other policies on the role. A setup says if the policy of the bucket has statements of others, but not what else others arranged there, such as replication or access points. So give `kms:TagResource`, `kms:CreateAlias`, `kms:UpdateAlias`, `iam:TagRole`, `iam:TagInstanceProfile`, `s3:TagResource` and `s3:PutBucketTagging` only to people whom you trust with your Nodes. Look at a plan that says `update` or `keep` before the first setup of an account: nobody should have made these resources yet.

## Without setup

- **No KMS and IAM at all:** launch with [`--enrollment fingerprint`](nodes.md#1-manual-enrollment---enrollment-fingerprint), and confirm the fingerprint of each Node by hand.
- **An administrator makes the resources by other means:** name both in `[providers.aws]`. The key must be an enabled symmetric `ENCRYPT_DECRYPT` key in the account and region of the Nodes, and the profile must hold exactly one role, with the [policy below](#policy-of-the-role).

```toml
[providers.aws]
enrollment_key_arn = "arn:aws:kms:eu-west-1:111122223333:key/<key-id>"
instance_profile_arn = "arn:aws:iam::111122223333:instance-profile/<name>"
```

### Policy of the role

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "kms:Decrypt",
      "Resource": "arn:aws:kms:REGION:ACCOUNT:key/KEY-ID",
      "Condition": {
        "Null": { "ec2:SourceInstanceArn": "false" },
        "StringEquals": {
          "kms:EncryptionContext:instance": "${ec2:SourceInstanceArn}",
          "kms:EncryptionContext:purpose": "kleya/enroll/1"
        }
      }
    }
  ]
}
```

If the Nodes download [binaries of your own](nodes.md#binaries-on-first-boot) from a private S3 bucket, the role also needs `s3:GetObject` on those objects.

## Remove everything

Terminate the Nodes of the region first. Then:

```bash
kleya --region eu-west-1 --profile admin node provider teardown aws --dry-run   # look first
kleya --region eu-west-1 --profile admin node provider teardown aws
```

It shows what goes and what stays, and asks before it removes anything. It removes the role with its policies, the instance profile, and the security group `kleya-service` in every VPC of the region. It refuses while the region has a Node that is not terminated, or a spot request that can still start one. It also refuses while an instance that Kleya did not start uses the instance profile `kleya-node-<region>`, because that instance would lose its role. A teardown does not look for instances in other regions, or for launch templates, Auto Scaling groups and spot requests of others that name the profile. Check those yourself if other people use the role.

```text
teardown of provider 'aws' in 111122223333/eu-west-1, as arn:aws:iam::111122223333:user/admin
  delete  iam-role-policy       kleya-node-eu-west-1/kleya-space-…  takes the access to …/work from every Node. What is stored there stays
  delete  iam-role-policy       kleya-node-eu-west-1/kleya-enroll   Nodes can then no longer open an enrollment secret
  delete  iam-instance-profile  kleya-node-eu-west-1                gives the role to an instance
  delete  iam-role              kleya-node-eu-west-1                the role of every Node
  delete  security-group        kleya-service (sg-…)                in vpc-…. The next launch makes a new one
  keep    s3-bucket             kleya-spaces-eu-west-1-…            in eu-west-1. It can hold Spaces, and costs what it stores. …
  keep    kms-key               alias/kleya-enroll (…)              It costs about 1 US dollar a month. …
```

**What stays unless you name it:**

| Option | What it does |
|---|---|
| `--delete-enrollment-key` | Schedules the deletion of the key in 30 days and deletes its alias. The key costs nothing from then on. A setup within the 30 days brings it back. If there are several, it brings back the oldest, and the plan has the command for the others |
| `--delete-space-bucket <NAME>` | Deletes the bucket for Spaces, if it is empty. This cannot be undone |

Kleya never empties a bucket. If you need none of the Spaces in it any more, delete every object and every version in it with other tools, for example with [Empty in the S3 console](https://docs.aws.amazon.com/AmazonS3/latest/userguide/empty-bucket.html). A version stays for 14 days after its object was deleted, so a bucket that looks empty can still be refused. Once the bucket is gone, anybody can take its name. If Nodes of another region use the bucket too, first take that access from them there, as below.

Kleya removes only what has its tags. Everything else of its name stays, and the plan names it. If somebody added a policy to the role, or uses the role in another instance profile, the plan has a `conflict` with the command that resolves it, and nothing is removed.

**It was a mistake.** The command prints the setup that brings everything back, also if it stops part way. Its last lines say what that setup leaves out, such as access to a bucket that no longer exists. A deleted bucket comes back empty, and S3 can refuse its name for an hour or more.

### Take one access from the Nodes

```bash
kleya --region eu-west-1 node provider teardown aws --space-access my-bucket/team/work
```

This removes the access of all Nodes of the region to that prefix, and nothing else. Nodes can run meanwhile, and lose the access once IAM has told all of S3. What is stored stays. For a Space that you set up with `--space work`, name the bucket of the setup: `kleya-spaces-eu-west-1-<hash>/work`.
