# Live AWS E2E Checks (`kleya-node-aws`)

This page documents opt-in verification of `kleya-node-aws` against a live AWS sandbox account (and its Floci emulator counterpart). Live AWS checks are **never** run in automated CI; run them only against a dedicated sandbox account, never production.

## Emulator check (Floci)

`crates/kleya-node-aws/tests/floci_node_lifecycle.rs` exercises EC2 Node launch, encrypted root EBS mappings, zero-ingress `kleya-service` security groups, `describe`, `list`, `find-by-nonce`, and `terminate` (including refusal to terminate unmanaged instances) against [Floci](https://floci.io/):

```bash
docker run -d --rm --name kleya-floci -p 4566:4566 \
  floci/floci@sha256:a1e100040c3930a17ac3cf475a26688bd9c11b87ddfed37a3064259312338687

KLEYA_TEST_FLOCI=1 KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566 \
AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_SESSION_TOKEN=test \
AWS_REGION=eu-west-1 \
  cargo nextest run -p kleya-node-aws --run-ignored all
```

## Live AWS IAM permissions

To run manual live checks with `kleya` + `kleya-node-aws`, the operator principal needs:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "Ec2Read",
      "Effect": "Allow",
      "Action": [
        "ec2:DescribeImages",
        "ec2:DescribeInstances",
        "ec2:DescribeSecurityGroups",
        "ec2:DescribeVpcs",
        "ec2:DescribeSubnets",
        "ec2:DescribeSpotInstanceRequests"
      ],
      "Resource": "*"
    },
    {
      "Sid": "Ec2Mutate",
      "Effect": "Allow",
      "Action": [
        "ec2:RunInstances",
        "ec2:TerminateInstances",
        "ec2:CreateTags",
        "ec2:CreateSecurityGroup",
        "ec2:CancelSpotInstanceRequests"
      ],
      "Resource": "*"
    },
    {
      "Sid": "SsmAmiAlias",
      "Effect": "Allow",
      "Action": "ssm:GetParameter",
      "Resource": "arn:aws:ssm:*::parameter/aws/service/ami-amazon-linux-latest/*"
    }
  ]
}
```

For `--enrollment secret` (the default), also grant `sts:GetCallerIdentity`, `iam:GetInstanceProfile` + `iam:PassRole` on the single-role enrollment instance profile, and `kms:DescribeKey` + `kms:Encrypt` on the dedicated enrollment KMS key (see [Nodes Guide — AWS EC2 provisioning](nodes.md#aws-ec2-provisioning-kleya-node-aws)).

### Optional tag-scoped guardrails

In shared sandboxes, restrict mutations to Kleya-tagged resources:
- `aws:RequestTag/kleya:managed = "true"` on `ec2:RunInstances` and `ec2:CreateTags`.
- `aws:ResourceTag/kleya:managed = "true"` on `ec2:TerminateInstances` and `ec2:CancelSpotInstanceRequests`.

Every instance launched by `kleya-node-aws`, with its volumes, network interface and spot request, and every security group that it makes, is tagged `kleya:managed=true` and `kleya:transport=iroh`.

## Manual live smoke procedure

1. Configure `~/.config/kleya/config.toml` with `default_provider = "aws"`. With a `kleya` that is not a release, also [name binaries of the same commit](nodes.md#binaries-on-first-boot).
2. Verify dry-run resolution without provisioning:
   ```bash
   kleya --region eu-west-1 launch --name e2e-smoke --enrollment fingerprint --dry-run
   ```
3. Launch, enroll (automatic `secret` or manual `fingerprint`), run an exec check, copy a file, and terminate:
   ```bash
   kleya launch --name e2e-smoke --wait-bootstrap
   kleya list
   kleya node exec e2e-smoke -- uname -a
   kleya terminate e2e-smoke --yes
   ```
   `kleya launch --wait-bootstrap` must return `0` on the first boot, without a reboot of the Node. Check this on Amazon Linux 2023 before each release: no automated test covers the file modes of a real first boot.

4. Check the coding harnesses of a newly launched Node. No automated test runs their real installers:
   ```bash
   kleya node exec e2e-smoke -- claude --version
   kleya node exec e2e-smoke -- codex --version
   kleya node exec e2e-smoke -- grep hasCompletedOnboarding .claude.json
   kleya node exec e2e-smoke -- no-such-program      # 74, names the program and the PATH
   ```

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

If an interrupted check leaves an EC2 instance behind, inspect Kleya-managed instances in the target region:

```bash
aws ec2 describe-instances \
  --filters 'Name=tag:kleya:managed,Values=true' \
            'Name=instance-state-name,Values=pending,running,stopping,stopped' \
  --query 'Reservations[].Instances[].[InstanceId,LaunchTime,Tags[?Key==`Name`].Value|[0]]' \
  --output table
```

Terminate stale test instances with `kleya terminate <name>` (or `aws ec2 terminate-instances`). Leave the zero-ingress `kleya-service` security group in place — `kleya-node-aws` reuses it idempotently across runs.
