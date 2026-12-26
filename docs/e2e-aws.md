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

[AWS Setup](aws-setup.md#permissions) has one policy for setting up and one for launching. Use exactly these in the checks below, with a principal for each, so that a right that is missing there shows.

## Setup and secret enrollment

In a sandbox account and a region without a setup:

1. `kleya --region <region> node provider setup aws --dry-run` prints four `create` lines and exits `0`.
2. `kleya --region <region> node provider setup aws`, answered with `n`, exits `10`. Then answered with `y`, it prints `4 changes made`.
3. The same command again prints `everything was in place, nothing was changed`, without a question.
4. Launch at once, so that the new instance profile is not known everywhere yet: `kleya --region <region> launch --name e2e-setup --wait-bootstrap` exits `0`.
5. `kleya --region <region> terminate e2e-setup --yes`, then [remove everything](aws-setup.md#remove-everything).
6. Set up once more. The first line of the plan is an `update` that cancels the deletion of the same key: it is found by its tags. Remove everything again.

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

Terminate stale test instances with `kleya terminate <name>` (or `aws ec2 terminate-instances`). Leave the zero-ingress `kleya-service` security group in place — `kleya-node-aws` reuses it idempotently across runs. A setup is [removed by hand](aws-setup.md#remove-everything).
