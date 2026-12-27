# Nodes Guide

Use **Nodes** when you want fast, isolated remote compute for builds, tests, or coding agents without the operational burden of SSH keys, bastion hosts, open firewall ports, or VPNs. Every Node connects over outbound post-quantum-authenticated QUIC so ephemeral AWS EC2 spot instances, persistent homelab servers, Mac workstations, and containers all behave identically from one CLI — while your local credentials and keychains stay off the remote machine.

Under the hood, a **Node** is any machine running `kleyad` (Core) and `kleya-noded` (Nodes execution capability) paired with your controller workstation over post-quantum `kleya/core/1` and `kleya/node/1`.

## Typical topologies

Because `kleyad` uses outbound-only QUIC with NAT traversal and relay fallback, Nodes fit a wide range of setups without changing your commands or network firewalls.

### 1. Workstation + ephemeral AWS EC2 burst Nodes

Spin up heavy ARM64 or x86_64 spot instances on demand for large compiles, integration tests, or agent runs, then terminate them when finished. Your workstation spawns short-lived `kleya-node-aws` to provision an EC2 spot instance with a zero-ingress security group, SSH masked, and a KMS-sealed pairing secret; on first boot, `kleya-enroll-aws` decrypts that secret via IMDSv2 + KMS (`--enrollment secret`) so the Node's `kleyad` opens outbound `kleya/core/1` and `kleya/node/1` tunnels straight to your workstation and serves `kleya-noded`.

![Workstation and ephemeral AWS EC2 burst Node diagram: on the workstation, kleya invokes short-lived kleya-node-aws over stdio RPC to launch an EC2 spot instance and seal an enrollment secret through AWS EC2, IAM, and KMS APIs. On the remote EC2 Node (with zero inbound ports and SSH masked), kleyad invokes boot-once kleya-enroll-aws to decrypt the secret via IMDSv2 and KMS, then establishes outbound iroh QUIC tunnels for kleya/core/1 and kleya/node/1 back to the workstation's kleyad to run PTY, exec, and file copy commands on kleya-noded.](assets/nodes-topology-aws.svg)

### 2. Persistent homelab, Mac mini, or bare-metal fleet

Pair Linux servers, Mac Studios, or office desktops sitting behind residential NAT or corporate firewalls with zero port forwarding and no cloud provider plugins. Enroll each host once with its 64-hex composite BLAKE3 fingerprint (`--enrollment fingerprint`), and your laptop's `kleya` + `kleyad` reaches them from anywhere over direct UDP hole-punching or an encrypted `iroh` relay fallback.

![Persistent homelab and bare-metal Nodes diagram: a laptop running kleya and kleyad with no cloud plugins connects outbound across a NAT or firewall boundary with zero port forwarding, using direct UDP hole-punching or an encrypted iroh relay, to reach a Mac Studio and a Linux workstation running kleyad and kleya-noded paired once via 64-hex composite BLAKE3 fingerprints.](assets/nodes-topology-homelab.svg)

### 3. Multi-agent parallel fleet with a shared Space

Drive several remote Nodes concurrently from one workstation while every Node mounts the same encrypted [Space](spaces.md) on its own exclusively leased workspace (`ws/agent-1`, `ws/agent-2`, `ws/agent-3`). Your workstation fans commands out to each isolated Node over `kleya/node/1`, while the Nodes' `kleya-spaced` daemons keep build caches fast on local NVMe, sync repository deltas peer-to-peer over `kleya/space/1`, and persist encrypted snapshots to shared S3 storage with zero branch collisions.

![Multi-agent parallel fleet diagram: one workstation running kleya and kleyad sends kleya/node/1 commands to three isolated remote Nodes (Node A, Node B, and Node C) running kleya-noded. Each Node mounts its own exclusively leased workspace (ws/agent-1, ws/agent-2, and ws/agent-3) from the same Space via kleya-spaced on local NVMe, syncing peer-to-peer over kleya/space/1 and persisting encrypted packlets to shared S3-compatible storage.](assets/nodes-topology-fleet.svg)

### 4. Headless container or CI runner Nodes

Drop `kleyad` and `kleya-noded` into an unprivileged container or ephemeral runner using `--readiness immediate` (or a custom `command` readiness probe) to get interactive PTY debugging, structured `RemoteJob` execution, and resumable BLAKE3 artifact download without installing an SSH server inside the image.

## Available plugins and extensibility

Nodes are built on Kleya's two-tier plugin architecture so compute provisioning, workload attestation, readiness checks, and terminal multiplexers can be swapped without modifying Core (`kleyad`) or `kleya-cli`:

| Extension point | Binary / interface | Built-in / shipped | Purpose |
|---|---|---|---|
| **Tier 1 execution daemon** | `kleya-noded` (`kleya/node/1`) | Shipped (`nodes` capability) | Runs on the remote host under `paired-controller-only` policy; handles `RemoteMachine`, `RemoteJob`, PTY/pipe `exec` & `harness`, `TerminalAdapter`, and resumable BLAKE3 `copy`. |
| **Tier 2 compute provider** | `kleya-node-<provider>` (`node-provider/v1`) | **`kleya-node-aws`** (EC2/SSM/IAM/KMS/STS) | Runs short-lived on your workstation to launch, list, describe, seal enrollment secrets, and terminate cloud VMs. Drop any custom `kleya-node-<provider>` binary (Hetzner, GCP, Fly, Proxmox, Tart, Docker, internal cloud) into trusted `bin_dir`. |
| **Tier 2 enrollment helper** | `kleya-enroll-<provider>` (`enroll-provider/v1`) | **`kleya-enroll-aws`** (IMDSv2 + KMS `Decrypt`) | Runs once on a cloud Node during `--enrollment secret` boot to attest instance identity and decrypt the 32-byte pairing secret without linking any cloud SDK into `kleyad`. |
| **Readiness probe** | `NodeDaemonConfig.readiness` | `cloud-init`, `immediate`, `command` | Controls when `kleya-noded` answers `Ready(true)` — AL2023 `cloud-init` + zero-SSH check on EC2, instant readiness on bare-metal/macOS/containers, or any custom argv probe (5s timeout). |
| **Terminal adapter** | `TerminalAdapter` JSON | Remote (`RemoteMachine.terminal`, e.g. `rex`) & local (`--local-adapter`) | Integrates persistent detached terminal multiplexers or desktop terminal launchers with `kleya node terminal`. |

Inspect installed compute provider plugins and manage capabilities from the CLI:

```bash
kleya node provider list
kleya node provider enable aws
kleya cap list --node dev
```

For the full capability bus specification and instructions on building new capabilities or plugins, see the [Capabilities](capabilities.md) reference. For details on how `kleya/core/1` enrollment and `kleya/node/1` encryption work on the wire, see [Networking & Encryption](networking.md).

## AWS EC2 provisioning (`kleya-node-aws`)

Enable the AWS compute provider plugin once:

```bash
kleya node provider enable aws
kleya node provider list
```

### Security posture of AWS Nodes

Every EC2 instance launched by `kleya-node-aws` enforces:
- **Zero-ingress security group (`kleya-service`):** Reuses or creates a security group in the target VPC with zero inbound rules and unrestricted outbound IPv4 (`-1`, `0.0.0.0/0`). If an existing `kleya-service` group allows any ingress, launch fails.
- **Encrypted root EBS volume:** Inspects the AMI via `ec2:DescribeImages` and sets `Encrypted = true` (AWS-managed `aws/ebs`) and `DeleteOnTermination = true` while preserving the AMI's root device name, type, IOPS, and throughput. [Its size](#disk-size) is 100 GiB unless you choose another.
- **IMDSv2 required:** Sets `HttpTokens = required` and `HttpEndpoint = enabled`.
- **SSH disabled:** First-boot user-data masks `ssh.service`, `ssh.socket`, `sshd.service`, and `sshd.socket`, verifies zero listeners on TCP port 22 via `/usr/local/libexec/kleya-check-ssh`, and never creates or attaches EC2 key pairs.
- **Idempotent launches & tagging:** Uses the 64-hex `launch_nonce` as the EC2 `ClientToken` and tags the instance, its volumes, its network interface and its spot request with `Name=<name>`, `kleya:managed=true`, and `kleya:transport=iroh`. A new `kleya-service` group gets the same tags with its own name, and `kleya:setup` and `kleya:region`. `kleya terminate` refuses to terminate unmanaged instances (exit `9`).
- **Tools:** The first boot installs zsh, tmux, Git, GitHub CLI, Rust, Node.js, Python, uv, `jj` and the coding harnesses Claude Code and Codex. If Codex cannot be installed, the Node becomes ready without it, and `/var/log/cloud-init-output.log` has a warning. To add another harness, install it with a job (`kleya node apply`) into `~/.local/bin`, which is on the `PATH` of every program that Kleya starts.
- **Independent systemd units:** Installs binaries to `/opt/kleya/bin/` (symlinked at `/usr/local/bin/kleya`) and enables `kleyad.service` and `kleya-noded.service`. When `"spaces"` is enabled, it also installs `nfs-utils` and `kleya-spaced@.service`, which `kleyad` starts for each Space. `kleyad.service` is limited to half of the instance's memory and restarts if it exceeds it. All programs together get [85 % of the memory](#memory).
- **Restart rule:** Installs `/etc/sudoers.d/90-kleya-restart`, which lets `kleyad` restart capability services and [nothing else](#letting-kleyad-restart-services).

### Disk size

A Node has a root disk of **100 GiB**. Choose 8 to 16,384 GiB with `--disk`, or set `disk_gib` in `[providers.aws]`:

```bash
kleya launch --name big --disk 300
```

AWS bills the disk while the Node exists. A disk smaller than the AMI is refused (exit `2`). Disks cannot be resized with `kleya`.

### Spot, on-demand and shutdown

- `--market spot` (default) or `--market on-demand` chooses the market of one launch, and `market` in `[providers.aws]` that of every launch.
- `spot_type = "one-time"` (default) ends the Node when AWS takes it back. With `spot_type = "persistent"` AWS stops it and starts it again when there is room. A configuration with `market = "on-demand"` may not set `spot_type`. `--market on-demand` works with either.
- A Node that shuts itself down is terminated, and its disk is deleted. With `persistent` it is only stopped, and its disk goes on costing money until `kleya terminate`.
- `kleya terminate` cancels the spot request before it terminates the instance, so AWS starts no other one. If it cannot be sure of that, the Node stays and the message says why. Repeat the command once the cause is gone.

If AWS has no room, `kleya launch` exits `71`. If a quota of your account is reached, it exits `72` and names the quota. Nothing was started in either case. See [Troubleshooting](troubleshooting.md#no-capacity-exit-71-or-quota-reached-exit-72).

### Binaries on first boot

On first boot, a Node downloads the Linux binaries of the release that your `kleya` is, and checks each with `sha256sum`. `kleya launch` reads the digests from `SHA256SUMS` of that release, so there is nothing to configure. If the release cannot be read or lacks a binary, the launch exits `74` before anything is created.

If your configuration has a `[providers.aws.artifacts]` table from an earlier version, remove it. It replaces the binaries of the release, and a Node with binaries of another version is refused.

**With a `kleya` that you built yourself**, there is no release with matching binaries, and `kleya launch` exits `2`. Build the Linux binaries from the same commit, upload them, and name them for the architecture of the Node, `arm64` or `x86_64`:

```toml
[providers.aws.artifacts.arm64]
kleyad = { url = "https://<your-host>/kleyad", sha256 = "<64-hex>" }
kleya-noded = { url = "https://<your-host>/kleya-noded", sha256 = "<64-hex>" }
kleya = { url = "https://<your-host>/kleya", sha256 = "<64-hex>" }
# Required for `--enrollment secret`:
kleya-enroll-aws = { url = "https://<your-host>/kleya-enroll-aws", sha256 = "<64-hex>" }
# Required when "spaces" is enabled:
kleya-spaced = { url = "https://<your-host>/kleya-spaced", sha256 = "<64-hex>" }
```

- `https://` URLs are allowed in both enrollment modes.
- `s3://` URLs are allowed only with `--enrollment secret` (using the instance profile's `s3:GetObject` permission).
- URLs cannot contain `'`, `@`, `?`, or `#` (no presigned query strings) and must be <= 2,048 bytes.

**From a build to a Node.** Commit first. A build with uncommitted changes names its commit with `-dirty`, which does not say what is in it.

1. On your workstation, build and install `kleya`, `kleyad`, `kleya-node-aws` and, for Spaces, `kleya-spaced` [from the source](getting-started.md#build-from-source) at that commit. `kleya daemon stop` ends the old `kleyad`; the next command starts the new one.
2. Give Nodes a place to read the binaries from: `kleya node provider setup aws --space-access my-bucket/kleya-dev`.
3. Check out the same commit on Linux, with the architecture of the Node and glibc 2.34 or older. A Node that you already have will do. There, with credentials that may write to the bucket:

   ```bash
   cargo build --release --locked
   base=s3://my-bucket/kleya-dev/$(git rev-parse HEAD)
   echo '[providers.aws.artifacts.arm64]'
   for b in kleyad kleya-noded kleya kleya-enroll-aws kleya-spaced; do
     aws s3 cp --only-show-errors "target/release/$b" "$base/$b" || break
     sum=$(sha256sum < "target/release/$b" | cut -d' ' -f1)
     echo "$b = { url = \"$base/$b\", sha256 = \"$sum\" }"
   done
   ```

4. For an `x86_64` Node, write `x86_64` for `arm64`. Put the six lines that this prints into `~/.config/kleya/config.toml` in place of an earlier table, and run `kleya launch --name dev`.

Repeat all steps but the second for another commit. A running Node gets a new `kleyad` and `kleya-noded` with [`kleya node update`](cli-reference.md#kleya-node-update), without a bucket. That does not replace `kleya` and `kleya-spaced` on the Node, so changes to these need a new one. Remove the table when you go back to a release.

### Enrollment modes: `secret` vs. `fingerprint`

#### 1. Manual enrollment (`--enrollment fingerprint`)

No KMS key or IAM instance profile is needed:

```bash
kleya launch --name dev --enrollment fingerprint --dry-run
kleya launch --name dev --enrollment fingerprint
```

`kleya launch` waits up to 600s for the EC2 instance to reach `running`, records a `Pending` binding in `~/.config/kleya/bindings/`, and prints the enrollment command. Obtain the 64-hex composite BLAKE3 host fingerprint out-of-band on the instance (e.g. via EC2 Serial Console or SSM: `kleyad fingerprint --system-node`), then complete pairing:

```bash
kleya node enroll dev --fingerprint <64-HEX>
```

#### 2. Automatic workload enrollment (`--enrollment secret`, default)

For hands-free bootstrap and pairing, let `kleya` make the KMS key, the IAM role and its instance profile, once for each account and region:

```bash
kleya --region eu-west-1 node provider setup aws
kleya --region eu-west-1 launch --name dev --wait-bootstrap
```

[AWS Setup](aws-setup.md) says what it makes, which permissions setting up and launching need, and how to use a key and profile of your own.

A launch finds these resources by name and checks their tags. If one is missing or not Kleya's, it exits `2` and names the command.

During enrollment, `kleya-node-aws` seals a 32-byte random secret with KMS bound to `purpose=kleya/enroll/1`, `instance=<instance-arn>`, `nonce`, `controller`, and `service` (`node_endpoint`). On the EC2 instance, `kleyad` invokes `kleya-enroll-aws`, which verifies the instance identity via `IMDSv2`, decrypts the secret via `kms:Decrypt`, verifies the returned `key_id`, and zeroizes plaintext memory.

### Launching with Spaces, machine config, and jobs

`kleya launch` executes post-bootstrap steps in deterministic order (waiting up to 15 minutes for enrollment and `kleya-noded` readiness unless `--no-wait-bootstrap` is set):

1. Enroll and verify `kleya-noded` readiness (`cloud-init` ended without errors, and SSH masked/closed).
2. Attach a Space and mount it at `~/space/<SPACE>` if `--space <SPACE>` is given (default workspace `main`, which is then the only one that the Node [may change](spaces.md#what-a-node-may-change), default `--lease-mode strict`, 24-hour grant TTL).
3. Apply persistent machine config if `--machine <FILE>` is given.
4. Attach the [Library](library.md#attach-it-at-launch) of `--library <LIBRARY>`, or else of `default_library` in the configuration. It is checked before anything is started.
5. Run a job snapshot if `--remote-job <FILE>` is given.
6. Open an interactive PTY login shell if `--connect` is given (requires a local TTY). With `--space` it is in the [workspace](spaces.md#programs-in-a-workspace), with the credentials and the author of the Space. The job of step 5 runs in its own directory.

`--preset NAME` gives the job and the shell a [secret](credentials.md#secrets-for-one-program). It asks before anything is launched, unless you have [approved the secret in advance](credentials.md#approving-secrets-in-advance).

```bash
kleya launch --name worker \
  --instance-type c7g.4xlarge --disk 200 \
  --space work --ws agent-1 \
  --machine machine.json \
  --remote-job job.json \
  --connect
```

stderr says what the launch waits for. Times count from the start of the command, and a reason that stays the same is repeated once a minute:

```text
launched: id=i-0123456789abcdef0 name=dev provider=aws scope=123456789012/us-west-1
running: 0 min 21 s; waiting for the Node to connect, for at most 15 min
paired: 1 min 40 s; waiting until the Node is ready
waiting: 1 min 41 s; cloud-init is running: stage 'modules-final'
waiting: 2 min 41 s; cloud-init is running: stage 'modules-final'
```

stdout gets `ready: id=<id> name=<name>` as soon as the Node is ready, before step 2, and `connect with: kleya connect <name>` at the end unless `--connect` is given. With `--no-wait-bootstrap` or `--enrollment fingerprint` the first line is `running: id=<id> name=<name>` instead, because nothing is known about the bootstrap yet.

A failed bootstrap ends the launch at once with exit `8`, and so does a Node of another version with exit `74`. The Node keeps running in both cases. See [A Node that is not ready](#a-node-that-is-not-ready).

Use `--no-wait-bootstrap` only when you want `launch` to return immediately after EC2 reports `running` (cannot be combined with `--wait-bootstrap`, `--connect`, `--space`, `--machine`, `--library`, or `--remote-job`).

### See how all Nodes are

```bash
kleya status
```

This asks your own machine and every Node that you have paired, at the same time. It works for Nodes of every provider and for those without one, needs no cloud login and changes nothing. What needs attention comes first, each with what helps:

```text
problem	dev	space 'work': access ends in 1h 40m. Before that, run kleya space attach work --node dev with the --ws or --shared-write that it should have
unknown	dev-3	did not answer within 15 s. It may be starting, stopped or gone. 'kleya list --provider aws' shows its state. 'kleya terminate dev-3 --provider aws' with the --region and --profile of its launch removes the record if it is gone, and asks before it ends one that is not
host	this-host	ok	disk 61%	memory 48%	load 2.1/10	-
host	dev	problem	-	-	-	-
host	dev-3	unknown	-	-	-	-
space	this-host	work	9h 5m left	main clean
space	dev	work	1h 40m left	api pending 3 files, web clean
```

Below that is a line for each host, and one for each Space on it with the time until its access ends and its workspaces. The command exits `0` if all is well, `1` if something needs attention, and `74` if nothing does but something could not be asked. A Node that does not answer holds up none of the others, and the command takes about 15 seconds then.

- **Disk, memory and load** are those of the machine on which you run the command. For those of a Node, run it there: `kleya node exec dev -- kleya status`. This needs a `kleya` on the Node. Only the disks of the home directory and of `/tmp` are measured, and not another one on which you [keep the local store of a Space](spaces.md#put-the-local-store-on-another-disk).
- **Some Nodes only:** `kleya status dev dev-2`.
- **More than 16 Nodes** are asked in turns, so it can take 15 seconds for each 16 that do not answer.
- **Do not take it as proof.** A Node reports about itself. Before you delete something, look at the Node or let `kleya terminate` unmount its Spaces.

See [`kleya status`](cli-reference.md#kleya-status) for every condition and the JSON.

### A Node that is not ready

`kleya-noded` does no work before its Node is ready. Every command then fails with exit `8` and the reason, for example:

```text
the Node is not ready: cloud-init failed in stage 'modules-final': <first error>
```

Add `--ignore-readiness` to `kleya node exec` or `kleya connect` to look at such a Node, which has no SSH. The reason is then only printed on stderr:

```bash
kleya node exec dev --ignore-readiness -- sudo tail -n 50 /var/log/cloud-init-output.log
```

The flag also passes over the check that SSH is off, and the Node can be half installed, so use it to examine a Node and not to work on it. If the bootstrap has failed, fix the cause, end the Node with `kleya terminate dev` and launch another: `cloud-init` does not run it again.

## Bare-metal, macOS, and container Nodes

Any Linux, macOS, or container host running `kleyad` and `kleya-noded` can be enrolled without any cloud compute provider plugin.

On the target host:

```bash
# Run kleyad and kleya-noded (user-scoped or via systemd/launchd)
kleyad serve &
kleya-noded serve --readiness immediate &

# Retrieve the 64-hex iroh EndpointId and 64-hex composite BLAKE3 fingerprint
kleya daemon status
kleya daemon fingerprint
```

On your controller workstation:

```bash
kleya node enroll my-mac \
  --endpoint <64-HEX-ENDPOINT-ID> \
  --fingerprint <64-HEX-FINGERPRINT> \
  --node-kind macos
```

Valid `--node-kind` values are `bare-metal` (default), `macos`, `container`, and `aws-ec2`. Because `kleya` checks `~/.config/kleya/bindings/` before consulting any compute provider plugin, all subsequent `kleya connect`, `kleya node ...`, `kleya cap ... --node`, and `kleya space attach --node` commands work with zero cloud plugins installed.

To run `kleya-noded` with a custom readiness probe on a non-EC2 host, pass `--config /etc/kleya/noded.json` (or `--readiness immediate` / `--readiness cloud-init`):

```json
{
  "readiness": { "kind": "immediate" },
  "state_dir": "/var/lib/kleya/nodes",
  "kleyad_socket": "/run/kleya/kleyad.sock"
}
```

With `cloud-init`, start `kleya-noded` only after the last stage of `cloud-init`: put `After=cloud-final.service` in its systemd unit, or in the unit of `kleyad` with `After=kleyad.service` in that of `kleya-noded`. Otherwise the Node can report that it is ready while a reboot is still in progress, because the record of the earlier boot can still be there. Nodes that `kleya launch` creates have this order.

## Persistent machine settings (`RemoteMachine`)

Apply a full atomic replacement of persistent machine settings with `kleya node configure HANDLE machine.json` (or `kleya launch --machine machine.json`). Document limit: **1 MiB** (`FILE_MAX`).

```json
{
  "version": 1,
  "cwd": "work",
  "env": {
    "EDITOR": "vim",
    "RUST_BACKTRACE": "1"
  },
  "files": {
    ".config/example/settings.toml": "mode = \"fast\"\n"
  },
  "terminal": null,
  "memory": "8GiB"
}
```

`memory` limits [the memory of each session](#memory) that starts from then on. It is a whole number with `MiB` or `GiB`, from `64MiB` to `16384GiB`. Leave it out, or use `null`, for the usual part. A Node that cannot limit memory refuses the document with exit code `2`.

Validation rules enforced strictly by `node-core` (`#[serde(deny_unknown_fields)]`):
- `version`: must be `1`.
- `cwd` *(optional)*: relative to the development user's home directory, no `..` traversal, no `null`.
- `env` *(optional)*: map of valid POSIX identifier names (`[A-Za-z_][A-Za-z0-9_]*`) to NUL-free strings; no duplicate keys. Keep secrets out of machine docs (use [Space credentials](credentials.md) instead).
- `files` *(optional)*: UTF-8 file contents keyed by paths strictly under `.config/` and outside `.config/kleya/` (no path traversal, no NUL bytes, no file/directory path collisions). Unchanged omitted files are removed on reconfiguration; failures roll back to the prior revision.
- `terminal` *(optional)*: remote `TerminalAdapter` JSON object or `null`.

### Skills and MCP servers

To give the coding harnesses on a Node the same skills and MCP servers as elsewhere, attach a [Library](library.md) with `kleya library attach`, or with `--library` when you launch it. Machine settings and the Library do not depend on each other, with one exception: settings that manage a file of the attached Library, or that set `HOME` or the directory of one of its harnesses (such as `CODEX_HOME`), are refused. To use them, first remove the Library with `kleya library detach --node <handle>`.

---

## Running jobs (`RemoteJob`)

Run a versioned, snapshotted job with `kleya node apply HANDLE job.json` (or `kleya launch --remote-job job.json`). Job JSON limit: **64 KiB** (`FRAME_MAX`); optional script limit: **1 MiB** (`FILE_MAX`).

```json
{
  "version": 1,
  "cwd": "work",
  "env": {
    "RUST_BACKTRACE": "1"
  },
  "script": "prepare.sh",
  "commands": [
    ["git", "--version"],
    ["cargo", "nextest", "run", "--workspace"]
  ]
}
```

- At least one of `script` or `commands` (`1..=64` entries) is required.
- `script` is a relative path resolved next to the local `job.json` on your workstation and snapshotted before upload. It runs with `bash -e`.
- Each entry in `commands` is a literal argv array (`1..=256` NUL-free strings, executable first — no shell interpolation).
- Each step streams stdout and stderr separately and stops on first failure.
- Never write a secret into a job. `kleya node apply dev job.json --preset npm` gives every step a [stored secret](credentials.md#secrets-for-one-program), after a question.

## Interactive `exec`, `harness`, and `connect`

```bash
# Pipe mode: separate stdin, stdout, stderr; zstd-compressed by default
kleya node exec dev -- git status --short

# Coding harness in pipe mode
kleya node harness dev -- codex exec -

# Coding harness in PTY mode (merged output, raw terminal, SIGWINCH resize)
kleya node harness dev --pty -- claude

# Attach and mount a Space, and start the harness in its workspace
kleya node harness dev --pty --space work --ws agent-1 -- claude

# Give the program a secret that you have stored with `kleya creds store`. It asks first,
# unless you have allowed it with `kleya creds approve agent`
kleya node harness dev --pty --preset agent -- claude

# Interactive login shell over PTY
kleya connect dev
```

- Foreground `connect`, `node exec`, and `node harness` return the remote child's exit code directly. `node exec` and `node harness` return `77` instead if the program failed after its session [ran out of memory](#memory).
- A program on the Node starts with `HOME`, `USER`, `LANG`, `PATH`, `KLEYA_RUNTIME_DIR`, and `TERM` with `--pty`, then the `env` of `RemoteMachine`, and the [secrets](credentials.md#secrets-for-one-program) of `--preset`. Nothing else is taken from `kleya-noded`. `KLEYA_RUNTIME_DIR` names the runtime directory of the daemons there, so `kleya` on the Node finds them: `kleya node exec dev -- kleya cap list` shows what runs on `dev`.
- If the program does not exist on the Node, the error names it and the directories that were searched: `program 'codex' not found in /home/ec2-user/.local/bin:…`.
- Pipe-mode `exec` and `harness` compress stdin, stdout, and stderr with zstd (fastest level, max 8 MiB decoder window). On multi-gigabit links or incompressible binary streams, set `KLEYA_NO_COMPRESSION=1` to bypass zstd.
- Pipe mode carries stdout and stderr apart. If you send both to one file or terminal, lines of one may appear earlier or later among those of the other than the program wrote them. To keep the order, join them on the Node (`sh -c 'make 2>&1'`) or use `--pty`.
- PTY sessions and interactive shells are not compressed and require a local TTY. Disconnecting stops attached foreground programs.
- Ctrl-C ends `connect`, `node exec`, `node harness`, `node apply`, `node configure` and `node copy` at once with exit code `130`, also while they wait for a Node that does not answer. A program that already runs on the Node gets `SIGTERM`, and `SIGKILL` 5 seconds later if it is still there. `kleya` does not wait for that, and does not show what the program still writes. In a PTY session, Ctrl-C goes to the program as soon as it runs.

## Memory

On a launched Node, a program that uses too much memory does not take the others down with it:

- All programs together may use 85 % of the memory. The rest is for `kleyad`, `kleya-spaced` and the system.
- One session may use 80 % of that, which is 68 % of the memory. A session is what one `connect`, `node exec`, `node harness`, `node terminal` or `node apply` starts, with everything that its programs start.

If a session reaches its limit, the kernel ends the process in it that uses the most, usually a compiler or linker. The build then fails with an error that its agent can read. Other sessions go on. When the program ends, `kleya` says on stderr what happened:

```text
memory ran out: the kernel ended 1 process of this session, which reached its limit of 20.9 GiB. The program ended with status 101
```

If the program failed, `node exec`, `node harness` and `node apply` exit `77`. If it coped with the loss and ended with `0`, they exit `0`. `connect` always keeps the status of the shell.

- **Another limit.** `--memory` sets one for a session, and `memory` in [the machine settings](#persistent-machine-settings-remotemachine) one for each session without `--memory`:

  ```bash
  kleya node exec dev --memory 8GiB -- cargo build
  ```

- **Several large sessions.** Two sessions that both use much can reach the 85 % together. The kernel then ends the largest process of all of them. If you run several agents, give each a limit so that all of them together stay below the 85 %.
- **`/tmp` is memory.** On Amazon Linux 2023, files in `/tmp` count as memory of the session that writes them, and stay after it. Put large ones on the disk, for example with `TMPDIR=/var/tmp`.
- **Change the 85 %.** `sudo systemctl set-property kleya.slice MemoryMax=90%` on the Node changes it at once, also for programs that run. Sessions that start later get 80 % of the new value.

### Nodes that you set up or launched earlier

`kleya node update` replaces binaries and not systemd units. Without the units below, sessions have no limit, and a lack of memory can stop `kleya-noded` with all its programs. Run this on such a host. It ends running sessions, also the one that you run it in:

```bash
sudo tee /etc/systemd/system/kleya.slice >/dev/null <<'UNIT'
[Slice]
MemoryMax=85%
UNIT
sudo mkdir -p /etc/systemd/system/kleya-noded.service.d
sudo tee /etc/systemd/system/kleya-noded.service.d/sessions.conf >/dev/null <<'UNIT'
[Service]
Slice=kleya.slice
Delegate=memory
OOMPolicy=continue
UNIT
sudo systemctl daemon-reload
sudo systemctl restart kleya-noded
```

`journalctl -u kleya-noded` then has the line `each session gets a control group of its own`. If it has `sessions have no memory limit`, the line gives the reason. This needs systemd and cgroup v2. macOS and most containers have no control groups that Kleya can use, so there a program can use up all memory, and `--memory` is refused with `this Node cannot limit memory: …`.

## External terminals (`TerminalAdapter`)

For persistent detached sessions (such as [Rex](https://www.superlogical.com/rex/docs/linux/installation)) or desktop terminal launchers, use `kleya node terminal`.

### Remote terminal adapter (configured in `RemoteMachine`)

Add a `"terminal"` object to `machine.json` and run `kleya node configure dev machine.json`:

```json
{
  "version": 1,
  "cwd": ".",
  "terminal": {
    "name": "rex",
    "launch": ["rex", "new", "--json", "--shell=none", "--"],
    "result": "rex-json"
  }
}
```

Then start a persistent session on the Node:

```bash
kleya node terminal dev -- claude
```

`kleya` prints the session reference (extracted from `{"session_id": "..."}` for `"rex-json"`, or a single line for `"line"`). With `--preset`, the adapter gets the [secrets](credentials.md#secrets-for-one-program) in its environment. A terminal server that it starts keeps them for all later sessions, and one that runs already may not pass them on.

### Local terminal adapter (`--local-adapter`)

Save a standalone `TerminalAdapter` JSON file (<= 64 KiB for `--local-adapter`):

```json
{
  "name": "desktop",
  "launch": ["/usr/local/bin/kleya-terminal-wrapper", "--"],
  "result": "line"
}
```

Run:

```bash
kleya node terminal dev --local-adapter desktop.json -- claude
```

`kleya` invokes your wrapper with `KLEYA_EXPECTED_ACCOUNT=<scope>` and appends `<kleya-exe> [--provider <p>] --expected-account <scope> node harness --pty [--preset <name[=variable]>]... <host_id> -- <argv...>`. The wrapper must print one non-empty reference (or `rex-json` payload) on stdout within 30 seconds.

## Resumable BLAKE3 file copy (`kleya node copy`)

Copy one regular file between your workstation and a Node. Prefix the path on the Node with `:` (exactly one of `SOURCE` or `DEST` must start with `:`):

```bash
# Download from Node (relative paths resolve from RemoteMachine cwd or home)
kleya node copy dev :build/out.tar.zst ./out.tar.zst
kleya node copy dev :~/logs/run.csv ./logs/
kleya node copy dev :data/big.bin . --resume

# Upload to Node (':' alone targets the Node's starting directory)
kleya node copy dev ./patch.diff :
kleya node copy dev ./config.bin :/tmp/config.bin --force
```

- **Integrity & atomicity:** The receiver writes to a temporary file beside the destination, verifies both byte length and full `BLAKE3` digest against the sender, calls `fsync`, sets the source's permission bits (`mode & 0o777`), and atomically renames into place. Success prints `copied N bytes blake3=<64-HEX>` (verifiable with `b3sum`).
- **No accidental overwrites:** Existing destination files fail with exit code `2` unless `--force` is passed.
- **Resumable downloads (`--resume`):** Applies to downloads from a Node only. Interrupted transfers keep partial bytes in `DEST.kleya-part` (mode `0600`, file-locked against concurrent copies). On resume, the Node verifies that the file still begins with the kept prefix's `BLAKE3` digest before streaming the remainder.
- **Compression:** Streams use zstd by default; set `KLEYA_NO_COMPRESSION=1` to disable.
- **Regular files only:** Directories, pipes, and devices are refused. To copy directories, stream `tar` over `kleya node exec`.

## Updating, revoking, and terminating Nodes

```bash
# Bring kleyad, then kleya-noded, on a paired Node to the revision of this kleya
kleya node update dev
kleya node update dev \
  --core-binary ./target/aarch64-unknown-linux-gnu/release/kleyad \
  --binary ./target/aarch64-unknown-linux-gnu/release/kleya-noded

# Stop trusting a Node on this host, then tell the Node, which may be offline.
# On a terminal, it then offers to end the Node's access to your Spaces
kleya node revoke dev

# Unmount the Spaces on the Node, terminate it via its compute provider, and remove the local binding
kleya terminate dev
kleya terminate dev --yes
```

If the machine is already gone, for example because AWS took a spot instance back, `kleya terminate` [removes its record](cli-reference.md#kleya-terminate) from this host, so that the name is free again.

`kleya terminate` ends by naming the [stored secrets](credentials.md#stored-secrets) that the Node had got. They work on until you end them at their issuers.

Commits in a Space are stored too, but stashes [stay on the Node](spaces.md#what-stays-on-a-host) and are lost, and so are tags if the Node is limited to workspaces. If a Space on the Node does not confirm that its edits are stored, `kleya terminate` keeps the Node and asks, also with `--yes`. See [`kleya terminate`](cli-reference.md#kleya-terminate).

`kleya` requires that `kleyad` and `kleya-noded` on the Node have its own build revision. After updating or rebuilding `kleya`, run `kleya node update HANDLE` before any other command to that Node. `KLEYA_ALLOW_REVISION_MISMATCH=1` lifts the check during development and is not needed to update.

- **Which files are pushed.** `kleyad` and `kleya-noded` from `bin_dir`, unless `--core-binary` and `--binary` name others. They must be built for the Node: a macOS workstation passes both flags with Linux files to update a Linux Node. In the release of your `kleya` they are in `kleya-daemon-<target>.tar.xz` and `node-daemon-<target>.tar.xz`. Files from `bin_dir` must pass the [trust checks](troubleshooting.md#trusted-bin_dir-and-plugin-permission-errors). `kleyad` is pushed only if the Node's revision differs.
- **What the Node checks.** It accepts a new `kleyad` only inside an authenticated session with its controller, compares size and `BLAKE3` digest, and runs the file once to check its revision. A binary that fails a check changes nothing.
- **The wait.** The Node restarts into the new `kleyad`, and `kleya` waits up to four minutes for it to return. A new `kleyad` that its controller does not reach within two and a half minutes is replaced by the previous one, as is one that stops earlier.
- **Hand-started daemons.** The rollback ends the process and leaves the restart to a supervisor. Run `kleyad` under systemd or launchd before you update a Node on which you started it by hand. Otherwise a failed update leaves it stopped until you start it again. On launched Nodes `kleyad.service` also restores the previous binary when the new one exits before its probation ends. Without such a hook, a `kleyad.pending` file beside `kleyad` marks a new binary that stopped by itself: move `kleyad.previous` back over `kleyad` and delete `kleyad.pending`.
- **Older Nodes.** A Node whose `kleyad` cannot complete the handshake of this `kleya` cannot be updated remotely. Relaunch it, or replace `kleyad` on the host.

### Letting `kleyad` restart services

`kleyad` does not run as root. After it has replaced a capability's binary on a Linux Node, it restarts the service with `sudo -n -- /usr/bin/systemctl restart -- kleya-noded.service`. In the same way it starts `kleya-spaced@<space>.service` when you attach a Space, and after a restart of the Node for each Space that has a [local store](spaces.md#what-stays-on-a-host) there. Nodes that you launch have a sudo rule for this. It allows `ec2-user` to restart services named `kleya-<capability>d` or `kleya-<capability>d@<instance>`. It does not allow `kleyad.service`, any other service, or any other action. sudo tells accounts apart and not programs, so your jobs on the Node, which run as the same account, can restart these services too.

If the restart fails, `kleyad` puts the previous binary back, restarts the service with it, and reports whether the service runs.

You need to act only on these hosts:

- **A Node launched before this rule existed.** On the stock Amazon Linux 2023 image `ec2-user` may use sudo without a password, which is enough, and `kleya node update` works as soon as it has brought the new `kleyad`. If you have removed that right, launch the Node again or add the rule.
- **A Linux host that you set up yourself**, with `kleyad` as a system service under an account without passwordless sudo. Add the rule.

To add it, run this on the host as a user with sudo rights. It needs sudo 1.9.10 or later (`sudo -V`):

```bash
account=ec2-user   # the account that runs kleyad
rule=$(mktemp)
printf '%s ALL=(root) NOPASSWD: /usr/bin/systemctl %s\n' "$account" \
  '^restart -- kleya-[a-z][a-z0-9-]{0,31}d(@[a-z0-9][a-z0-9-]{0,62})?[.]service$' >"$rule"
sudo visudo -cf "$rule" &&
  sudo install -m 0440 -o root -g root "$rule" /etc/sudoers.d/90-kleya-restart
rm -f "$rule"
```

Check it as the account that runs `kleyad`. This restarts nothing, and prints the command if it is allowed:

```bash
sudo -n -l /usr/bin/systemctl restart -- kleya-noded.service
```

`kleyad` cannot enable or disable services on a launched Node. `kleya cap enable nodes --node HANDLE` works because `kleya-noded.service` is enabled at launch, and `spaces` needs only its binary on the Node. `kleya cap disable --node` fails with exit `74` and names the command to run on the Node, or for `spaces` the units of its Spaces.

### Revoking a Node

`kleya node revoke HANDLE` takes effect on your host first. It closes every open session with the Node, and your `kleyad` refuses the Node from then on, also after a restart. `kleya` then tells the Node, which drops its own binding. If the Node is offline or does not answer, the command exits `76`. The revocation still holds, and you can repeat the command later to tell the Node.

- **All handles of a machine.** Revoking one handle revokes every handle that belongs to the same machine.
- **Pairing again.** A revoked pairing never comes back. Terminate a cloud Node and launch another. Give a manual Node a new handle, with a new `binding.json` on the Node for that handle, and enroll it again.
- **Spaces of the Node.** A revoked Node keeps its access to Spaces until its grant expires (`--grant-ttl-hours`). On a terminal, `kleya node revoke` therefore looks for the Node in every Space configured on this host, and asks whether to end its access:

  ```text
  node 'dev' (3f9c…e1) still has access to Spaces 'docs', 'work'. End that and change the keys of each? Edits that the Node has not stored will not be accepted. [y/N] (60 s, then no)
  ```

  This needs the root key of each Space, `kleya-spaced` and access to the bucket. A yes does the same as [`kleya space revoke`](spaces.md#removing-a-member) for each Space. The Node itself is already revoked when the question appears, whatever you answer. In scripts, add `--spaces` to do it without a question. Without a terminal and without the flag, the command only reminds you.
- **Spaces that are left.** For each Space whose access did not end, the command prints the reason and the `kleya space revoke SPACE --node HANDLE` to run. This includes Spaces that do not list the Node: if it unmounted the Space, it can still hold a grant that has not expired. Their keys are not changed.
- **Secrets that it got.** The command names the [stored secrets](credentials.md#stored-secrets) that were sent to the Node. It may still have them, so end each at its issuer and store a new one.
- **What you still have to do.** Revoking does not remove the Node's access to the bucket. Do that with your storage provider. If the Node still cooperates, first unmount its Spaces, so that its edits are stored, and run `kleya space creds revoke SPACE --node HANDLE`, both before `kleya node revoke`. A Space that the Node has unmounted no longer lists it, so also run `kleya space revoke SPACE --node HANDLE` for each of them.

## Building a custom compute provider plugin (`node-provider/v1`)

Any executable named `kleya-node-<provider>` installed in trusted `bin_dir` (valid `PluginName`: `^[a-z][a-z0-9-]{0,31}$`) can plug into `kleya launch`, `list`, `terminate`, and `node provider` without modifying `kleya-core` or `kleya-cli`.

### Wire contract

- **Transport:** Line-delimited UTF-8 JSON on stdin (requests) and stdout (responses), max **64 KiB** (`FRAME_MAX`) per line, no embedded newlines. Write all diagnostics exclusively to stderr.
- **Protocol string:** `"node-provider/v1"`. Every request includes monotonic `"id"` (`>= 1`) and `"protocol": "node-provider/v1"`.
- **Requests (`"kind"` tag, kebab-case):**
  - `describe-provider` → reply `provider-info` (`provider`, `protocol`, `version`, `backends`). A plugin with one kind of machine lists one backend:

    ```json
    {"name": "vm", "node_kind": "container", "enrollment_modes": ["fingerprint"], "markets": [], "spaces": "mount"}
    ```

    `name` matches `^[a-z][a-z0-9-]{0,31}$`. The first enrollment mode is the default. `markets` lists `spot` and `on-demand`, or nothing. `spaces` is `mount` if the Node can mount a Space, else `none`: `kleya` then refuses `--space` before it launches.
  - `enrollment-preflight` (`backend`, `enrollment`, `provider_config`) → reply `preflight` (`scope`, `backend`, `enrollment`, and `delivery_key` for `secret` only). It comes before every launch and dry run. `backend` and `enrollment` are missing if the operator did not choose: use your defaults. Refuse a backend or mode that you do not have with `config-invalid`, and never answer with another one.
  - `launch` (`spec`: `NodeLaunchSpec`) → reply `launched` (`dry_run_summary` OR `node`). `spec` has the `backend` and `enrollment` of your preflight, and the Node in the reply must have that `backend`. Never start anything if `dry_run` is `true`. It has `disk_gib` only with `--disk`. Refuse a size that you cannot give with `config-invalid`.
  - `wait-running` (`node_id`, `timeout_seconds`, `provider_config`) → reply `node` with the same `node_id`.
  - `list` (`name`, `provider_config`) → reply `nodes` (`nodes`, `unread`). `unread` is `[]`, or names each backend to which access was denied: `{"backend": "vm", "reason": "…"}`. If anything else goes wrong, answer with an error, so that nobody takes a missing Node for a terminated one. With `name`, answer with the Nodes that have exactly this name: `kleya` ignores others, also those without a name. While `unread` is not empty, `kleya` accepts IDs only. The `state` of a Node is `pending`, `running`, `stopping`, `stopped`, `terminating`, `terminated` or `unknown`. Use `terminating` and `terminated` only for a machine that will never run again: `kleya` then gives its name to another Node.
  - `describe` (`node_id`, `provider_config`) → reply `node` with the same `node_id`. `kleya` asks this first for any handle, also for a name, and before `kleya terminate` asks its question. Answer `not-found` or `config-invalid` if it is not the ID of a Node. After any other error `kleya` does not look for a name. With `not-found` you can send `scope`, the account and region in which you looked, as in `node`. `kleya terminate` then removes the record of the Node with its key, so send it only if you have verified both and are sure that no machine there has the ID. If you could not read the backend that the ID belongs to, answer with an error or leave `scope` out. `kleya` refuses a Node whose `managed` is `false` (exit `9`).
  - `find-by-nonce` (`launch_nonce`, `provider_config`) → reply `nodes`, as for `list`.
  - `terminate` (`node_id`, `provider_config`) → reply `ok`. It is also sent for a Node that has ended, so that you can settle what it leaves behind.
  - `enrollment-seal` (`delivery_key`, `host_id`, `nonce`, `controller`, `node_endpoint`, `secret_b64`, `provider_config`) → reply `sealed` (`envelope_b64`).
  - `cancel` → abort any in-flight wait and reply `ok` before exiting cleanly on stdin EOF.
- **A Node** (`ProviderNode`) has `provider`, `scope`, `node_id`, `backend`, `node_kind`, `state` and `managed`, and if you know them `name`, `instance_type` (your name for its size), `market`, `started_at`, `expires_at` (both RFC 3339) and `summary`. `node_kind` is `bare-metal`, `macos` or `container`.
- **Plugins from before `backends`:** `kleya launch` exits `74` before it starts anything, and `kleya node provider list` leaves the plugin out with a note, as it does with any that gives no valid answer. A `kleya` from before `backends` sends a `launch` without `backend` and cannot read the reply: refuse it with `config-invalid`, as `kleya-node-aws` does. Add `backends` to `provider-info`, the new fields to `preflight` and each Node, and `unread` to `nodes`.
- **Structured errors:** `{"kind":"error","id":<id>,"code":"<code >","message":"..."}` where `code` is one of `config-invalid` (exit `2`), `not-found` (exit `3`), `timeout` (exit `6`), `unmanaged` (exit `9`), `cancelled` (exit `10`), `provider` (exit `70`), `capacity` (exit `71`), or `quota` (exit `72`). Use the last two only if nothing was started.
- **Text fields:** Names, scopes, summaries, versions, messages and `dry_run_summary` should be single lines. `kleya` shows control characters in them [as escapes](cli-reference.md#stream----json-output-contract), a line feed as `\n`.
- **Stderr** goes directly to the operator's terminal. Escape control characters there yourself, above all in text that came from a cloud API.
- **Invalid replies:** A line that is too long, is not the expected JSON or breaks a rule of the schema exits `74`. The message names the plugin and does not quote the line.

See [`crates/node-core/src/provider.rs`](../crates/node-core/src/provider.rs), [`crates/kleya-node-aws/`](../crates/kleya-node-aws/), and the [Capabilities](capabilities.md) reference for the complete schema, `enroll-provider/v1` helper contract, and reference implementation.
