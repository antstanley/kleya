# Nodes Guide

Use **Nodes** when you want fast, isolated remote compute for builds, tests, or coding agents without the operational burden of SSH keys, bastion hosts, open firewall ports, or VPNs. Every Node connects over outbound post-quantum-authenticated QUIC so ephemeral AWS EC2 spot instances, persistent homelab servers, Mac workstations, and containers all behave identically from one CLI — while your local credentials and keychains stay off the remote machine.

Under the hood, a **Node** is any machine running `kleyad` (Core) and `kleya-noded` (Nodes execution capability) paired with your controller workstation over post-quantum `kleya/core/1` and `kleya/node/1`.

## Typical topologies

Because `kleyad` uses outbound-only QUIC with NAT traversal and relay fallback, Nodes fit a wide range of setups without changing your commands or network firewalls.

### 1. Workstation + ephemeral AWS EC2 burst Nodes

Spin up heavy ARM64 or x86_64 spot instances on demand for large compiles, integration tests, or agent runs, then terminate them when finished. `kleya-node-aws` creates a zero-ingress security group, masks SSH completely, and pairs automatically via IMDSv2 + KMS (`--enrollment secret`).

```text
  Laptop / Workstation                   AWS VPC (zero inbound ports, SSH masked)
  ┌─────────────────────────┐            ┌───────────────────────────────────────┐
  │ kleya CLI               │  EC2/KMS   │ EC2 Node (m8g.xlarge / c7g.4xlarge)   │
  │  ├─ kleya-node-aws ─────┼───────────▶│  ├─ kleyad.service (iroh QUIC)        │
  │  └─ kleyad ◀════════════╪════════════╪══╡  ├─ kleya-enroll-aws (boot once)   │
  │                         │ kleya/core │  └─ kleya-noded.service (exec/PTY)    │
  └─────────────────────────┘ kleya/node └───────────────────────────────────────┘
```

### 2. Persistent homelab, Mac mini, or bare-metal fleet

Pair Linux servers, Mac Studios, or office desktops sitting behind residential NAT or corporate firewalls. No cloud provider plugin is required — enroll once with the host's 64-hex composite BLAKE3 fingerprint (`--enrollment fingerprint`) and connect from anywhere.

```text
  Laptop (anywhere)                      Home / Office NAT (no port forwarding)
  ┌───────────────────┐                  ┌─────────────────────────────────────┐
  │ kleya + kleyad    │◀══ direct UDP ══▶│ Mac Studio (kleyad + kleya-noded)   │
  │                   │    or iroh relay │ Linux workstation (kleyad + noded)  │
  └───────────────────┘                  └─────────────────────────────────────┘
```

### 3. Multi-agent parallel fleet with a shared Space

Drive several remote Nodes concurrently from one workstation while every Node mounts the same encrypted [Space](spaces.md) on its own exclusively leased workspace (`ws/agent-1`, `ws/agent-2`, ...). Each agent runs in an isolated OS environment with local NVMe build caches and zero branch collisions.

```text
                       ┌── kleya/node/1 ──▶ Node A (kleya-noded + kleya-spaced: ws/agent-1)
  Workstation (kleya) ─┼── kleya/node/1 ──▶ Node B (kleya-noded + kleya-spaced: ws/agent-2)
                       └── kleya/node/1 ──▶ Node C (kleya-noded + kleya-spaced: ws/agent-3)
                                               ▲            ▲            ▲
                                               └──── kleya/space/1 + S3 ─┘
```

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
- **Encrypted root EBS volume:** Inspects the AMI via `ec2:DescribeImages` and sets `Encrypted = true` (AWS-managed `aws/ebs`) and `DeleteOnTermination = true` while preserving the AMI's root device name, size, type, IOPS, and throughput.
- **IMDSv2 required:** Sets `HttpTokens = required` and `HttpEndpoint = enabled`.
- **SSH disabled:** First-boot user-data masks `ssh.service`, `ssh.socket`, `sshd.service`, and `sshd.socket`, verifies zero listeners on TCP port 22 via `/usr/local/libexec/kleya-check-ssh`, and never creates or attaches EC2 key pairs.
- **Idempotent launches & tagging:** Uses the 64-hex `launch_nonce` as the EC2 `ClientToken` and tags every instance with `Name=<name>`, `kleya:managed=true`, and `kleya:transport=iroh`. `kleya terminate` refuses to terminate unmanaged instances (exit `9`).
- **Independent systemd units:** Installs binaries to `/opt/kleya/bin/` (symlinked at `/usr/local/bin/kleya`) and enables `kleyad.service`, `kleya-noded.service`, and (when `"spaces"` is enabled) `kleya-spaced@.service` + `nfs-utils`.

### Pinning Linux release artifacts

`kleya-node-aws` fetches pinned Linux executables on first boot and verifies each file with `sha256sum`. Configure `[providers.aws.artifacts.arm64]` (and/or `.x86_64`) in `~/.config/kleya/config.toml`:

```toml
default_provider = "aws"

[providers.aws]
region = "eu-west-1"
instance_type = "m8g.xlarge"
market = "spot"
ami_alias = "amazon-linux-2023-arm64"

[providers.aws.artifacts.arm64]
kleyad = { url = "https://dl.kleya.dev/releases/v0.1.0-rc.7/kleyad-aarch64-unknown-linux-gnu", sha256 = "<64-hex>" }
kleya-noded = { url = "https://dl.kleya.dev/releases/v0.1.0-rc.7/kleya-noded-aarch64-unknown-linux-gnu", sha256 = "<64-hex>" }
kleya = { url = "https://dl.kleya.dev/releases/v0.1.0-rc.7/kleya-aarch64-unknown-linux-gnu", sha256 = "<64-hex>" }
# Required for `--enrollment secret`:
kleya-enroll-aws = { url = "https://dl.kleya.dev/releases/v0.1.0-rc.7/kleya-enroll-aws-aarch64-unknown-linux-gnu", sha256 = "<64-hex>" }
# Required when "spaces" is enabled:
kleya-spaced = { url = "https://dl.kleya.dev/releases/v0.1.0-rc.7/kleya-spaced-aarch64-unknown-linux-gnu", sha256 = "<64-hex>" }
```

SHA-256 digests for all raw Linux executables (`<bin>-{aarch64,x86_64}-unknown-linux-gnu`) are published in `https://dl.kleya.dev/releases/v0.1.0-rc.7/SHA256SUMS` (signed with `SHA256SUMS.sigstore.bundle`).

- `https://` URLs are allowed in both enrollment modes.
- `s3://` URLs are allowed only with `--enrollment secret` (using the instance profile's `s3:GetObject` permission).
- URLs cannot contain `'`, `@`, `?`, or `#` (no presigned query strings) and must be <= 2,048 bytes.

### Enrollment modes: `secret` vs. `fingerprint`

#### 1. Zero-setup manual enrollment (`--enrollment fingerprint`)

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

For hands-free bootstrap and pairing:

1. Create a dedicated symmetric `ENCRYPT_DECRYPT` KMS key (`SYMMETRIC_DEFAULT`) in your target AWS account and region.
2. Create an IAM role trusted by `ec2.amazonaws.com` and an IAM instance profile containing **only that single role**.
3. Grant the role `kms:Decrypt` restricted to its own EC2 instance ARN and `kleya/enroll/1`:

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

If hosting binaries in private S3, also allow `s3:GetObject` on those exact object ARNs.

4. Ensure your operator credentials allow EC2 launch/describe/subnet/SG/AMI reads, `ssm:GetParameter` on `/aws/service/ami-amazon-linux-latest/*`, `sts:GetCallerIdentity`, `iam:GetInstanceProfile`, `iam:PassRole` for the enrollment role, and `kms:DescribeKey` + `kms:Encrypt` on the enrollment key.
5. Export the two ARNs and launch:

```bash
export KLEYA_AWS_ENROLLMENT_KEY_ARN="arn:aws:kms:eu-west-1:123456789012:key/..."
export KLEYA_AWS_ENROLLMENT_PROFILE_ARN="arn:aws:iam::123456789012:instance-profile/kleya-enroll"

kleya launch --name dev --wait-bootstrap
```

During enrollment, `kleya-node-aws` seals a 32-byte random secret with KMS bound to `purpose=kleya/enroll/1`, `instance=<instance-arn>`, `nonce`, `controller`, and `service` (`node_endpoint`). On the EC2 instance, `kleyad` invokes `kleya-enroll-aws`, which verifies the instance identity via `IMDSv2`, decrypts the secret via `kms:Decrypt`, verifies the returned `key_id`, and zeroizes plaintext memory.

### Launching with Spaces, machine config, and jobs

`kleya launch` executes post-bootstrap steps in deterministic order (waiting up to 15 minutes for enrollment and `kleya-noded` readiness unless `--no-wait-bootstrap` is set):

1. Enroll and verify `kleya-noded` readiness (`cloud-init status` = `done` and SSH masked/closed).
2. Attach a Space if `--space <SPACE>` is given (default workspace `main`, default `--lease-mode strict`, 24-hour grant TTL).
3. Apply persistent machine config if `--machine <FILE>` is given.
4. Run a job snapshot if `--remote-job <FILE>` is given.
5. Open an interactive PTY login shell if `--connect` is given (requires a local TTY).

```bash
kleya launch --name worker \
  --instance-type c7g.4xlarge \
  --space work --ws agent-1 \
  --machine machine.json \
  --remote-job job.json \
  --connect
```

Use `--no-wait-bootstrap` only when you want `launch` to return immediately after EC2 reports `running` (cannot be combined with `--wait-bootstrap`, `--connect`, `--space`, `--machine`, or `--remote-job`).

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
  "terminal": null
}
```

Validation rules enforced strictly by `node-core` (`#[serde(deny_unknown_fields)]`):
- `version`: must be `1`.
- `cwd` *(optional)*: relative to the development user's home directory, no `..` traversal, no `null`.
- `env` *(optional)*: map of valid POSIX identifier names (`[A-Za-z_][A-Za-z0-9_]*`) to NUL-free strings; no duplicate keys. Keep secrets out of machine docs (use [Space credentials](credentials.md) instead).
- `files` *(optional)*: UTF-8 file contents keyed by paths strictly under `.config/` and outside `.config/kleya/` (no path traversal, no NUL bytes, no file/directory path collisions). Unchanged omitted files are removed on reconfiguration; failures roll back to the prior revision.
- `terminal` *(optional)*: remote `TerminalAdapter` JSON object or `null`.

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

## Interactive `exec`, `harness`, and `connect`

```bash
# Pipe mode: separate stdin, stdout, stderr; zstd-compressed by default
kleya node exec dev -- git status --short

# Coding harness in pipe mode
kleya node harness dev -- codex exec -

# Coding harness in PTY mode (merged output, raw terminal, SIGWINCH resize)
kleya node harness dev --pty -- claude

# Attach a Space automatically before starting the harness
kleya node harness dev --pty --space work --ws agent-1 -- claude

# Interactive login shell over PTY
kleya connect dev
```

- Foreground `connect`, `node exec`, and `node harness` return the remote child's exit code directly.
- Pipe-mode `exec` and `harness` compress stdin, stdout, and stderr with zstd (fastest level, max 8 MiB decoder window). On multi-gigabit links or incompressible binary streams, set `KLEYA_NO_COMPRESSION=1` to bypass zstd.
- PTY sessions and interactive shells are not compressed and require a local TTY. Disconnecting stops attached foreground programs.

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

`kleya` prints the session reference (extracted from `{"session_id": "..."}` for `"rex-json"`, or a single line for `"line"`).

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

`kleya` invokes your wrapper with `KLEYA_EXPECTED_ACCOUNT=<scope>` and appends `<kleya-exe> [--provider <p>] --expected-account <scope> node harness --pty <host_id> -- <argv...>`. The wrapper must print one non-empty reference (or `rex-json` payload) on stdout within 30 seconds.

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
# Push a verified kleya-noded binary to a paired Node (uses bin_dir/kleya-noded or --binary)
kleya node update dev
kleya node update dev --binary ./target/aarch64-unknown-linux-gnu/release/kleya-noded

# Revoke this controller's HostBinding on a live Node (marks local binding Revoked)
kleya node revoke dev

# Gracefully release reachable Spaces, terminate via compute provider, and remove local binding
kleya terminate dev
kleya terminate dev --yes
```

`kleya` checks that local `kleya` and remote `kleya-noded` match build revisions. On mismatch, run `kleya node update HANDLE` (or set `KLEYA_ALLOW_REVISION_MISMATCH=1` temporarily during development).

## Building a custom compute provider plugin (`node-provider/v1`)

Any executable named `kleya-node-<provider>` installed in trusted `bin_dir` (valid `PluginName`: `^[a-z][a-z0-9-]{0,31}$`) can plug into `kleya launch`, `list`, `terminate`, and `node provider` without modifying `kleya-core` or `kleya-cli`.

### Wire contract

- **Transport:** Line-delimited UTF-8 JSON on stdin (requests) and stdout (responses), max **64 KiB** (`FRAME_MAX`) per line, no embedded newlines. Write all diagnostics exclusively to stderr.
- **Protocol string:** `"node-provider/v1"`. Every request includes monotonic `"id"` (`>= 1`) and `"protocol": "node-provider/v1"`.
- **Requests (`"kind"` tag, kebab-case):**
  - `describe-provider` → reply `provider-info` (`provider`, `protocol`, `version`, `node_kinds`, `enrollment_modes`).
  - `enrollment-preflight` (`provider_config`) → reply `preflight` (`scope`, `delivery_key`).
  - `launch` (`spec`: `NodeLaunchSpec`) → reply `launched` (`dry_run_summary` OR `node`).
  - `wait-running` (`node_id`, `timeout_seconds`, `provider_config`) → reply `node`.
  - `list` (`name`, `provider_config`) → reply `nodes`.
  - `describe` (`node_id`, `provider_config`) → reply `node`.
  - `find-by-nonce` (`launch_nonce`, `provider_config`) → reply `nodes`.
  - `terminate` (`node_id`, `provider_config`) → reply `ok`.
  - `enrollment-seal` (`delivery_key`, `host_id`, `nonce`, `controller`, `node_endpoint`, `secret_b64`, `provider_config`) → reply `sealed` (`envelope_b64`).
  - `cancel` → abort any in-flight wait and reply `ok` before exiting cleanly on stdin EOF.
- **Structured errors:** `{"kind":"error","id":<id>,"code":"<code >","message":"..."}` where `code` is one of `config-invalid` (exit `2`), `not-found` (exit `3`), `timeout` (exit `6`), `unmanaged` (exit `9`), `cancelled` (exit `10`), or `provider` (exit `70`).

See [`crates/node-core/src/provider.rs`](../crates/node-core/src/provider.rs), [`crates/kleya-node-aws/`](../crates/kleya-node-aws/), and the [Capabilities](capabilities.md) reference for the complete schema, `enroll-provider/v1` helper contract, and reference implementation.
