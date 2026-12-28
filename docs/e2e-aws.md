# Live AWS E2E Checks (`kleya-node-aws`)

This page is for people who work on Kleya. You do not need it to use Kleya. It lists checks of the AWS plugin that somebody runs by hand, against an emulator on your own machine or against a real AWS account.

**The checks in a real account cost money, and they make and delete resources.** Use an account that is only for tests, and never one with anything that you need. CI does not run them.

## Emulator check (Floci)

[Floci](https://floci.io/) imitates AWS on your own machine, so this check needs Docker and no account. `crates/kleya-node-aws/tests/floci_node_lifecycle.rs` launches a Node, looks at its disk and its security group, finds it again, and ends it. It also checks that Kleya does not end an instance that it did not launch, runs the setup twice, with and without a Space, and then removes it and sets it up again:

```bash
docker run -d --rm --name kleya-floci -p 4566:4566 \
  floci/floci@sha256:a1e100040c3930a17ac3cf475a26688bd9c11b87ddfed37a3064259312338687

KLEYA_TEST_FLOCI=1 KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566 \
AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_SESSION_TOKEN=test \
AWS_REGION=eu-west-1 \
  cargo nextest run -p kleya-node-aws --run-ignored all
```

## Live AWS IAM permissions

[AWS Setup](aws-setup.md#permissions) has one policy each for setting up, for tearing down and for launching. Use exactly these in the checks below, each with a user or role of its own. A right that is missing there then shows.

## Setup and secret enrollment

Use a sandbox account and a region without a setup. Setting up needs only `kleya` and a `kleya-node-aws` of the same commit in `bin_dir`. For the launches, a `kleya` that is not a release also needs [binaries of the same commit](nodes.md#binaries-on-first-boot), which that page also says how to upload. `admin` is a profile that may do everything, `setup`, `teardown` and `launch` have only the policies above.

```bash
region=<region>
account=<account-id>
```

1. **Plan.** `kleya --profile setup --region $region node provider setup aws --dry-run` prints on stdout a line with the account, the region and the caller, then four lines with `create`: `kms-key`, `iam-role`, `iam-role-policy`, `iam-instance-profile`. It exits `0`, and stderr ends with `dry run: nothing was changed`.
2. **Another account.** The same command with `--account 000000000000` exits `2` and names both accounts.
3. **Decline.** `kleya --profile setup --region $region node provider setup aws`, answered with `n`, exits `10`. Repeat step 1: it still prints four `create` lines.
4. **Apply.** The command of step 3, answered with `y`, prints `[1/4]` to `[4/4]`, each with `done`, then `provider 'aws' is set up in <account>/<region>: 4 changes made`, and exits `0`.
5. **Launch at once**, so that the new instance profile is not known everywhere yet: `kleya --provider aws --profile admin --region $region launch --name e2e-setup --wait-bootstrap` exits `0`. This profile has no condition on tags, which KMS can take five minutes to apply.
6. **Repeat.** `kleya --profile setup --region $region node provider setup aws --account $account --yes` prints four `keep` lines and `everything was in place, nothing was changed`, and exits `0`.
7. **What a Node may do.** `kleya node exec e2e-setup -- aws sts get-caller-identity` shows the role `kleya-node-<region>`. `kleya node exec e2e-setup -- aws s3api list-buckets` and `kleya node exec e2e-setup -- aws kms list-keys --region $region` are refused with `AccessDenied`. A secret for another instance stays closed. Seal one with the profile `admin`, and try to open it on the Node:

   ```bash
   key=$(aws --profile admin kms describe-key --region $region \
     --key-id alias/kleya-enroll --query KeyMetadata.Arn --output text)
   other=arn:aws:ec2:$region:$account:instance/i-00000000000000000
   blob=$(aws --profile admin kms encrypt --region $region --key-id "$key" \
     --plaintext dGVzdA== --encryption-context "purpose=kleya/enroll/1,instance=$other" \
     --query CiphertextBlob --output text)
   kleya node exec e2e-setup -- sh -c "echo $blob | base64 -d > /tmp/blob && \
     aws kms decrypt --region $region --key-id $key --ciphertext-blob fileb:///tmp/blob \
     --encryption-context purpose=kleya/enroll/1,instance=$other"
   ```

   The last command must fail with `AccessDeniedException`. With the ARN of the Node itself in `other`, it must print the plaintext `dGVzdA==`.
8. **The launch policy.** Five minutes after step 4, `kleya --provider aws --profile launch --region $region launch --name e2e-policy --wait-bootstrap` exits `0`. If the account never had a spot instance, the profile also needs `iam:CreateServiceLinkedRole`.
9. **Terminate** with the same policy: `kleya --provider aws --profile launch --region $region terminate e2e-setup --yes`, and the same for `e2e-policy`. Both exit `0`.
10. **Tear down**, as described [below](#teardown), and return here. Without the checks for Spaces, leave out its steps 1, 4, 5, 11 and 12, expect one `delete` less and no `s3-bucket`, and run `teardown --delete-enrollment-key` at the end.
11. **Bring the key back.** Step 1 now prints `update` for `kms-key` with `cancel its deletion, enable it, rotate it each year, give it the alias`, and three `create` lines. Apply it as in step 4: `4 changes made`, and the alias names the same key as before.
12. **Clean up.** `kleya --profile teardown --region $region node provider teardown aws --delete-enrollment-key`, answered with `y`. Then look for what is left:

    ```bash
    aws --profile admin kms list-aliases --region $region \
      --query "Aliases[?AliasName=='alias/kleya-enroll']"
    aws --profile admin iam get-role --role-name kleya-node-$region
    aws --profile admin iam get-instance-profile --instance-profile-name kleya-node-$region
    aws --profile admin resourcegroupstaggingapi get-resources --region $region \
      --tag-filters Key=kleya:managed,Values=true --query 'ResourceTagMappingList[].ResourceARN'
    ```

    The first prints `[]`, the next two fail with `NoSuchEntity`. The last can still list the key, which KMS deletes after 30 days and does not charge until then, and the terminated instances with their volumes for about an hour.

## Teardown

Run this as step 10 of the setup above, in the same shell, after steps 1 to 11 of the [storage for Spaces](#storage-for-spaces). By then `e2e-setup` and `e2e-policy` are terminated, and `e2e-space` runs. `$bucket`, `$other` and `s3` come from there.

```bash
teardown() { kleya --profile teardown --region $region node provider teardown aws "$@"; }
nodes() { kleya --provider aws --profile launch --region $region "$@"; }
```

1. **A Node is left.** `teardown` exits `2`, says `still has Nodes of kleya`, and names `e2e-space` with its ID and `running`. Nothing is asked and nothing is removed. Run `kleya space unmount e2e` and `nodes terminate e2e-space --yes`, and repeat `teardown` at once: the Node is named with `shutting-down`. Go on when `nodes list` shows it as `terminated` or no longer.
2. **A spot request outlives its instance.** Only this step starts something that starts itself again, so do not leave it half done. It needs `spot_type = "persistent"` in `[providers.aws]`:

   ```bash
   nodes launch --name e2e-spot --market spot                 # exits 0
   id=$(aws --profile admin ec2 describe-instances --region $region \
     --filters Name=tag:Name,Values=e2e-spot Name=instance-state-name,Values=running \
     --query 'Reservations[].Instances[].InstanceId' --output text)
   aws --profile admin ec2 terminate-instances --region $region --instance-ids "$id"
   aws --profile admin ec2 wait instance-terminated --region $region --instance-ids "$id"
   teardown --dry-run
   ```

   The last command exits `2`. It names a `sir-…` with `open spot request` or `active spot request`, or an instance that the request has started since. If it names a `sir-…`, it also has an `aws ec2 cancel-spot-instance-requests` command. Then clean up, and remove `spot_type` from the configuration:

   ```bash
   request=$(aws --profile admin ec2 describe-spot-instance-requests --region $region \
     --filters Name=tag:Name,Values=e2e-spot --query 'SpotInstanceRequests[].SpotInstanceRequestId' \
     --output text)
   aws --profile admin ec2 cancel-spot-instance-requests --region $region \
     --spot-instance-request-ids $request                      # "State": "cancelled"
   aws --profile admin ec2 describe-spot-instance-requests --region $region \
     --spot-instance-request-ids $request --query 'SpotInstanceRequests[].InstanceId'
   ```

   If the last command prints another instance than `$id`, terminate it with `aws --profile admin ec2 terminate-instances --region $region --instance-ids <ID>`. EC2 may start it without the tags of a Node.
3. **Plan.** `teardown --dry-run` exits `0`. It prints `delete` for `kleya-space-…`, `kleya-enroll`, the instance profile, the role and the security group, in this order, and `keep` for `s3-bucket` and `kms-key`, the latter with `about 1 US dollar a month`. The way back below has `--space-access $bucket/e2e`.
4. **One access.** `teardown --space-access $bucket/e2e`, answered with `y`, prints `[1/1] delete iam-role-policy …: done`, `1 resource removed` and the setup that brings it back. Run that setup with `--profile setup` in place of `--profile teardown`, and answer `y`: `1 change made`.
5. **A filled bucket.** `teardown --delete-space-bucket $bucket --dry-run` exits `2`, with `conflict  s3-bucket` and `it holds …, and kleya never empties a bucket`.
6. **Something of others.**

   ```bash
   aws --profile admin iam attach-role-policy --role-name kleya-node-$region \
     --policy-arn arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore
   teardown --dry-run     # exits 2: conflict  iam-role, with an `aws iam detach-role-policy …` command
   ```

   Run that command with `--profile admin` in place of `--profile teardown`. `teardown --dry-run` exits `0` again.
   Then an instance of somebody else, which gets the profile after its launch. It costs less than a cent if you terminate it at once:

   ```bash
   image=$(aws --profile admin ssm get-parameter --region $region --output text --query Parameter.Value \
     --name /aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64)
   other_id=$(aws --profile admin ec2 run-instances --region $region --image-id "$image" \
     --instance-type t4g.nano --query 'Instances[0].InstanceId' --output text)
   aws --profile admin ec2 wait instance-running --region $region --instance-ids "$other_id"
   teardown --dry-run     # exits 0: it does not use the profile
   aws --profile admin ec2 associate-iam-instance-profile --region $region \
     --instance-id "$other_id" --iam-instance-profile Name=kleya-node-$region
   teardown --dry-run     # exits 2: `Kleya did not start`, the ID and `running`
   aws --profile admin ec2 stop-instances --region $region --instance-ids "$other_id"
   aws --profile admin ec2 wait instance-stopped --region $region --instance-ids "$other_id"
   teardown --dry-run     # exits 2 with `stopped`
   aws --profile admin ec2 terminate-instances --region $region --instance-ids "$other_id"
   aws --profile admin ec2 wait instance-terminated --region $region --instance-ids "$other_id"
   teardown --dry-run     # exits 0
   ```

   If the second `teardown --dry-run` exits `0`, repeat it after some seconds: EC2 can show the profile late.
7. **Decline.** `teardown`, answered with `n`, exits `10`. `teardown --dry-run` still prints five `delete` lines.
8. **Tear down.** `teardown`, answered with `y`, prints `[1/5]` to `[5/5]`, each with `done`, then `5 resources removed`, `not removed:` for the bucket and the key, and the way back. It exits `0`. A line `waiting for security-group …` can come first, for some minutes.
9. **Repeat.** `teardown` prints two `keep` lines and `there was nothing to remove`, asks nothing, and exits `0`.
10. **The way back.** Run the setup that step 8 printed, with `--profile setup` in place of `--profile teardown`, and answer `y`. It prints `keep` for `kms-key`, `create` for the role, its two policies and the instance profile, and `4 changes made`. `teardown --account $account --yes` asks nothing and prints `4 resources removed`: no launch has made a security group since.
11. **Empty the bucket.** This destroys the Space, so check the name first:

    ```bash
    echo $bucket
    s3 list-object-versions --bucket $bucket --no-paginate --output json \
      --query '{Objects: [Versions, DeleteMarkers][][].{Key: Key, VersionId: VersionId}}' > versions.json
    s3 delete-objects --bucket $bucket --delete file://versions.json --query Errors
    ```

    One round deletes at most 1,000. Repeat the last two commands until `versions.json` has `"Objects": []`, for which `delete-objects` would fail with `MalformedXML`.
12. **The bucket and the key.** `teardown --delete-space-bucket $bucket --delete-enrollment-key`, answered with `y`, prints `[1/2] delete s3-bucket …: done`, `[2/2] delete kms-key …: done` and `2 resources removed`. After the way back it says `for the bucket of the setup, which is gone, add: --space NAME --space-region <other>`. If the Space left an unfinished upload, the plan has a `conflict` that says so: end it with `s3 abort-multipart-upload`. Then:

    ```bash
    s3 head-bucket --bucket $bucket                            # 404
    aws --profile admin kms describe-key --region $region --key-id "$key" \
      --query KeyMetadata.KeyState                             # "PendingDeletion"
    rm versions.json
    ls ~/.config/kleya/spaces/e2e.*                            # e2e.json, e2e.key and maybe e2e.access
    ```

    The Space is gone, so delete the last files too, or a later run refuses the name `e2e`.

If you stop part way, `teardown --dry-run` shows what is left. Nothing here costs money for long but a running Node, a spot request, the key and what the bucket stores.

What AWS does here and the tests cannot show: how long EC2 holds the security group, whether IAM answers `DeleteConflict` for a while after a deletion, how soon it shows a profile that an instance got after its launch, and whether the policy is enough.

## Storage for Spaces

Run this after step 4 of the setup above, in the same region, and before step 10. The bucket lies in a second region. Take `us-east-1`, where `CreateBucket` behaves differently, unless that is the region of the Nodes. Your workstation needs `kleya-spaced` of the same commit in `bin_dir`, and `kleya cap enable spaces`.

```bash
other=us-east-1
setup() { kleya --profile setup --region $region node provider setup aws "$@"; }
s3() { aws --profile admin --region $other s3api "$@"; }
```

1. **Plan.** `setup --space e2e --space-region $other --dry-run` prints four `keep` lines, then these two, and exits `0`:

   ```text
   create  s3-bucket        kleya-spaces-<region>-<hash>                 in <other>: private, encrypted, for TLS alone. …
   create  iam-role-policy  kleya-node-<region>/kleya-space-<hash>       lets each Node of the region read, write and delete kleya-spaces-<region>-<hash>/e2e/
   ```

2. **Apply.** `setup --space e2e --space-region $other`, answered with `y`, prints `[1/2]` and `[2/2]`, each with `done`. It ends with `S3 can take 15 minutes to turn versioning on everywhere. …` and the `kleya space init e2e …` command, which names `<other>`. Set `bucket=<name from the plan>`. Then `setup --space e2e`, without `--space-region`, prints six `keep` lines and `nothing was changed`, and `to make each new Space, run:` without a wait.
3. **What S3 has.**

   ```bash
   s3 get-bucket-versioning --bucket $bucket --query Status                   # "Enabled"
   s3 get-bucket-policy-status --bucket $bucket --query PolicyStatus.IsPublic # false
   s3 get-public-access-block --bucket $bucket                                # four times true
   s3 get-bucket-ownership-controls --bucket $bucket                          # BucketOwnerEnforced
   s3 get-bucket-encryption --bucket $bucket                                  # AES256
   s3 get-bucket-tagging --bucket $bucket                                     # the three kleya: tags
   s3 get-bucket-lifecycle-configuration --bucket $bucket \
     --query 'Rules[].ID'            # kleya-unfinished-uploads, kleya-replaced-and-deleted
   curl -s -o /dev/null -w '%{http_code}\n' https://$bucket.s3.$other.amazonaws.com/   # 403
   s3 head-bucket --bucket $bucket                                            # exits 0
   s3 head-bucket --bucket $bucket --endpoint-url http://s3.$other.amazonaws.com       # 403, without TLS
   ```

4. **Repair.** The plan names exactly what is wrong, and applying it puts that right:

   ```bash
   s3 delete-bucket-policy --bucket $bucket
   s3 put-bucket-versioning --bucket $bucket --versioning-configuration Status=Suspended
   setup --space e2e --dry-run    # update  s3-bucket  …  refuse requests without TLS, turn versioning on
   setup --space e2e              # answer y: [1/1] … done
   setup --space e2e --dry-run    # six keep lines
   ```

5. **Hand over.** Without its tags the bucket is a conflict, and the command in the message resolves it:

   ```bash
   s3 delete-bucket-tagging --bucket $bucket
   setup --space e2e --dry-run    # exits 2: conflict, with an `aws s3control tag-resource …` command
   ```

   Run that command as printed. It exits `0`, and the plan has six `keep` lines again. If S3 still shows the old tags, repeat after a minute.
6. **A bucket that does not exist.** `setup --space-access <bucket-that-does-not-exist>/x --dry-run` exits `2`, with `conflict` and `there is no bucket …`.
7. **Make the Space.** Wait 15 minutes after step 4. Then run `export AWS_PROFILE=admin` and the `kleya space init e2e …` command as printed. It prints `initialized space 'e2e' …` and exits `0`. `s3 list-objects-v2 --bucket $bucket --prefix e2e/ --query 'Contents[].Key'` shows `e2e/manifest.sealed`.
8. **Launch a Node with it:** `kleya --provider aws --profile admin --region $region launch --name e2e-space --space e2e` exits `0`. If it fails with `AccessDenied` from S3, step 9 shows whether the policy is the reason. The Node runs all the same.
9. **What a Node may do.**

   ```bash
   run() { kleya node exec e2e-space -- aws --region $other s3api "$@"; }
   run put-object --bucket $bucket --key e2e/probe             # exits 0
   run head-object --bucket $bucket --key e2e/probe            # exits 0
   run get-object --bucket $bucket --key e2e/missing /tmp/x    # NoSuchKey, and not AccessDenied
   run head-object --bucket $bucket --key e2e/missing          # 404, and not 403
   run put-object --bucket $bucket --key e2e/probe --if-none-match '*'   # PreconditionFailed
   run list-objects-v2 --bucket $bucket --prefix e2e/          # exits 0
   run list-objects-v2 --bucket $bucket                        # AccessDenied
   run list-objects-v2 --bucket $bucket --prefix e2e           # AccessDenied: also other Spaces
   run get-object --bucket $bucket --key other/x /tmp/x        # AccessDenied
   run put-object --bucket $bucket --key e2e2/x                # AccessDenied
   run list-object-versions --bucket $bucket --prefix e2e/     # AccessDenied
   run put-bucket-versioning --bucket $bucket \
     --versioning-configuration Status=Suspended               # AccessDenied
   run delete-bucket-policy --bucket $bucket                   # AccessDenied
   ```

   `NoSuchKey` and `404` for a missing object matter because `kleya-spaced` takes nothing else for "missing". AWS does not document how it applies the condition on `s3:prefix` there. The role of a real Node, with the same kind of condition, got these answers on 2026-12-27, and `403` for an object outside its prefix.
10. **A deleted object can be restored**, and a Node cannot destroy its versions:

    ```bash
    run delete-object --bucket $bucket --key e2e/probe         # exits 0, "DeleteMarker": true
    s3 list-object-versions --bucket $bucket --prefix e2e/probe    # a delete marker and a version
    version=$(s3 list-object-versions --bucket $bucket --prefix e2e/probe \
      --query 'Versions[0].VersionId' --output text)
    run delete-object --bucket $bucket --key e2e/probe --version-id "$version"    # AccessDenied
    ```

11. **Use the Space, and hand its workspace over.** A workspace belongs to one host at a time. The Node stores its files and releases it, and the workstation reads them once it has attached it:

    ```bash
    kleya node exec e2e-space -- sh -c 'echo hello > ~/space/e2e/ws/main/probe.txt'
    kleya node exec e2e-space -- kleya space ws release e2e main   # released workspace 'main' in space 'e2e'
    kleya space mount e2e
    kleya space ws attach e2e main
    cat ~/space/e2e/ws/main/probe.txt                          # hello
    ```

12. **Clean up** with the [teardown](#teardown), which uses the Node, the Space and the filled bucket first and then removes them. The last check of the setup, for resources with the tags, must also find nothing with `--region $other`.

## Manual live smoke procedure

1. Configure `~/.config/kleya/config.toml` with `default_provider = "aws"`. With a `kleya` that is not a release, also [name binaries of the same commit](nodes.md#binaries-on-first-boot).
2. Look at the plan, which starts nothing:
   ```bash
   kleya --region eu-west-1 launch --name e2e-smoke --enrollment fingerprint --dry-run
   ```
3. Launch a Node, run a command and copy a file. The Node needs [a setup](aws-setup.md) in this region.
   ```bash
   kleya launch --name e2e-smoke --wait-bootstrap
   kleya list
   kleya node exec e2e-smoke -- uname -a
   kleya node copy e2e-smoke :/etc/os-release ./os-release
   ```
   `kleya launch --wait-bootstrap` must return `0` on the first boot, without a reboot of the Node. Check this on Amazon Linux 2023 before each release: no automated test covers the file modes of a real first boot.

4. Check the coding harnesses and Node.js of a newly launched Node. No automated test runs their real installers:
   ```bash
   kleya node exec e2e-smoke -- claude --version
   kleya node exec e2e-smoke -- codex --version
   kleya node exec e2e-smoke -- npx --version        # Node.js without a login shell
   kleya node exec e2e-smoke -- zsh -lc 'node -v'    # the same Node.js in a login shell
   kleya node exec e2e-smoke -- bash -lc 'node -v'
   # Warns that mise.toml is skipped, and prints the version: mise reads /etc/mise.
   kleya node exec e2e-smoke -- sh -c 'mkdir -p t && cd t && echo "env.A = \"1\"" > mise.toml && node -v'
   kleya node exec e2e-smoke -- grep hasCompletedOnboarding .claude.json
   kleya node exec e2e-smoke -- no-such-program      # 74, names the program and the PATH
   ```
   Then attach the Library of [Getting started](getting-started.md#give-your-agents-a-library) with a real server. No row may be `missing-command`.

5. Check that a harness gets a login. Store a token of your own first, and end it at its issuer afterwards:
   ```bash
   kleya creds store agent
   kleya node harness e2e-smoke --pty --preset agent -- claude -p 'say hello'
   kleya node exec e2e-smoke -- env | grep -c CLAUDE_CODE_OAUTH_TOKEN      # 0: only that program had it
   ```

6. Check an approval in advance with a new Node, and then with one that replaces it. It needs a mounted Space `work`. `< /dev/null 2> log` takes the terminal away, so nothing can be asked:
   ```bash
   kleya creds approve agent --hours 1                                     # answer y
   kleya launch --name e2e-a --space work --ws agent-1
   kleya node harness e2e-a --preset agent --space work --ws agent-1 -- claude -p 'say hello' < /dev/null 2> log
   grep 'without asking' log                                               # names agent, the Node and the end
   kleya node harness e2e-a --space work --ws agent-1 -- codex --version
   ```
   Terminate the instance `e2e-a` in the AWS console, so that it keeps its workspace as a reclaimed one does. Then replace it:
   ```bash
   kleya space ws attach work agent-1 --takeover
   kleya space ws release work agent-1
   kleya launch --name e2e-b --space work --ws agent-1
   kleya node harness e2e-b --preset agent --space work --ws agent-1 -- claude -p 'say hello' < /dev/null 2> log
   kleya creds approve --end
   kleya node harness e2e-b --preset agent -- claude -p 'say hello' < /dev/null 2> log    # 10, sends nothing
   kleya creds status agent                                                # both Nodes, approved
   kleya terminate e2e-b --yes
   ```
   On a Mac, repeat the first `kleya node harness` after an update of `kleya`. macOS then wants to ask whether the new version may read the item, and without a terminal the command must exit `10` and send nothing.
7. The sections below use this Node too. End it after them:
   ```bash
   kleya terminate e2e-smoke --yes
   ```

## Manual `kleyad` update and rollback

Restart and rollback of `kleyad` depend on `kleyad.service`, which the automated tests do not run. Check both on a launched Node, with `kleyad` and `kleya-noded` built for it from a newer commit and with `kleya` and the local `kleyad` built from that same commit:

1. Push a build that exits when it starts. It must report the right revision, or the Node refuses it:
   ```bash
   revision=$(kleyad revision)
   printf '#!/bin/sh\n[ "$1" = revision ] && echo %s && exit 0\nexit 1\n' "$revision" > ./broken-kleyad
   kleya node update e2e-smoke --core-binary ./broken-kleyad --binary ./kleya-noded
   ```
   The command exits `74` after four minutes and names the previous revision. On the Node, `journalctl -u kleyad` shows `restored the previous daemon`, `/opt/kleya/bin/kleyad revision` prints the previous revision, and `/opt/kleya/bin/kleyad.pending` does not exist.
2. Push the good build:
   ```bash
   kleya node update e2e-smoke --core-binary ./kleyad --binary ./kleya-noded
   ```
   The command prints both `updated` lines. On the Node, `systemctl show -p MainPID kleyad` is unchanged by the update, and `kleyad.pending` does not exist. Three minutes later the new revision still runs.

## Memory of a launched Node

An automated test covers sessions that use too much memory, with a unit of its own. Check the units of a real Node after each change to them. On an instance with 4 GiB or more:

```bash
kleya node exec e2e-smoke -- systemctl show kleya-noded -p Slice -p Delegate -p OOMPolicy -p NRestarts
kleya node exec e2e-smoke -- sh -c 'cat /proc/self/cgroup; cat /sys/fs/cgroup/kleya.slice/memory.max'
```

The first prints `Slice=kleya.slice`, `Delegate=yes`, `OOMPolicy=continue` and `NRestarts=0`, the second a path that ends in `session-` and 64 digits. Keep `kleya connect e2e-smoke` open in one terminal, and use up the memory of a session in another:

```bash
kleya node exec e2e-smoke --memory 256MiB -- bash -c 'tail /dev/zero; echo "the shell goes on after $?"'
```

It prints `the shell goes on after 137` and, on stderr, `memory ran out: the kernel ended 1 process of this session, which reached its limit of 256 MiB. The program ended with status 0`, and exits `0`. With `exit 1` at the end of the script it exits `77`. The shell in the first terminal still answers, and `NRestarts` is still `0`. Without `--memory`, the same happens at 68 % of the memory of the instance.

## Restart rule of a launched Node

A test installs the sudo rule with the lines of the bootstrap script, for a temporary account without other sudo rights, and checks what it allows and refuses. It adds an account, a sudo rule and units and removes them again. Run it on a disposable Amazon Linux 2023 host, as a user with passwordless sudo:

```bash
cargo nextest run -p kleya-daemon --test restart_rule --run-ignored all
```

On a launched Node, check the rule without the general right that the image gives `ec2-user`. Keep a root shell open until you have put that right back:

```bash
sudo mv /etc/sudoers.d/90-cloud-init-users /root/
sudo -n -l /usr/bin/systemctl restart -- kleya-noded.service   # prints the command
sudo -n /usr/bin/systemctl stop -- kleya-noded.service         # a password is required
```

Then, on the workstation, `kleya node update e2e-smoke` prints `updated kleya-noded on e2e-smoke`, and `kleya cap update nodes --node e2e-smoke` succeeds as well. So does `kleya cap update spaces --node e2e-smoke`, without a restart. Push a `kleya-noded` that exits when it starts:

```bash
printf '#!/bin/sh\nexit 1\n' > ./broken-noded
kleya node update e2e-smoke --binary ./broken-noded
```

The command exits `74` and ends with `rolled back`. `kleya node exec e2e-smoke -- true` still works. In the root shell, restore the general right with `mv /root/90-cloud-init-users /etc/sudoers.d/`.

## Orphan cleanup

A check that was interrupted can leave an EC2 instance behind, which costs money. This lists all instances of Kleya in the region:

```bash
aws ec2 describe-instances \
  --filters 'Name=tag:kleya:managed,Values=true' \
            'Name=instance-state-name,Values=pending,running,stopping,stopped' \
  --query 'Reservations[].Instances[].[InstanceId,LaunchTime,Tags[?Key==`Name`].Value|[0]]' \
  --output table
```

End each one that you do not need with `kleya terminate <name>`, or with `aws ec2 terminate-instances`. The security group `kleya-service` can stay: it costs nothing, and the next launch uses it again. `kleya node provider teardown aws` [removes the setup](aws-setup.md#remove-everything).
