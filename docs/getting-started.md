# Getting Started

This guide walks through installing Kleya, enabling capabilities and compute providers, launching or enrolling your first **Node**, creating and mounting your first **Space**, and keeping binaries up to date.

## 1. Prerequisites

- **OS & architecture:** Linux (`x86_64` or `aarch64`, glibc >= 2.34) or macOS on Apple Silicon (`aarch64`).
- **For cloud Nodes (AWS):** An AWS account with working credentials in the standard AWS SDK chain (`aws sso login`, `aws login`, `AWS_PROFILE`, or environment variables) and a default VPC in your target region (or an explicit `subnet_id`).
- **For Spaces:** An S3-compatible bucket (AWS S3, Cloudflare R2, Tigris, or MinIO) with standard AWS SDK credentials (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` or profile), plus `nfs-utils` on Linux hosts (macOS includes `mount_nfs` natively).

## 2. Install `kleya` and `kleyad`

### Release installer (recommended)

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/antstanley/kleya/releases/download/v0.1.0-rc.7/kleya-cli-installer.sh | sh
```

The installer places `kleya` into `~/.cargo/bin/` or `~/.local/bin/`. `kleyad` has an installer of its own, `kleya-daemon-installer.sh`, in the same release. Run it too, so that `kleyad` is in the same trusted `bin_dir` as `kleya`, or build both from source as below. To install by hand, take `kleyad` from `kleya-daemon-<target>.tar.xz` on the [releases page](https://github.com/antstanley/kleya/releases). The [README](../README.md#manual-download) lists the archive of each binary. Releases up to `v0.1.0-rc.7` contain `kleya` alone: with those, build `kleyad` from source.

### Build from source

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya

# Core workstation binaries
cargo install --path crates/kleya-cli --locked
cargo install --path crates/kleya-daemon --locked

# Optional: Spaces capability daemon and AWS compute provider plugin
cargo install --path crates/space-daemon --locked
cargo install --path crates/kleya-node-aws --locked

# Optional: Needed only on hosts that act as remote Nodes
cargo install --path crates/node-daemon --locked
cargo install --path crates/kleya-enroll-aws --locked
```

> **Trusted `bin_dir` requirement:** `kleya` resolves companion binaries (`kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-*`, `kleya-auth-*`) from `capabilities.bin_dir` (defaulting to the canonical directory containing the `kleya` binary, falling back to `~/.local/bin`). That directory and every binary inside it must be owned by you or `root`, must not be symlinks, and must not be group- or world-writable (`chmod 755` or `700`).

Verify the installation and local Core daemon:

```bash
kleya --version
kleya daemon status
```

`kleyad` auto-starts on demand whenever a command needs the mesh transport and stops automatically after 15 minutes of workstation inactivity with no registered capabilities.

## 3. Enable capabilities and compute providers

Kleya ships optional Tier 1 capabilities (`nodes`, `spaces`) and Tier 2 compute provider plugins (`aws`, or third-party plugins).

```bash
# Inspect local capabilities
kleya cap list

# Install/verify the local Spaces daemon (`kleya-spaced`)
kleya cap enable spaces

# Install/verify the AWS compute provider plugin (`kleya-node-aws`)
kleya node provider enable aws
kleya node provider list
```

`enable` installs the binary from the release of your `kleya`'s version. It downloads the archive over TLS 1.3 (`X25519MLKEM768` preferred), checks its BLAKE3 digest against `blake3.sum`, and has the new binary report its version before it is put in place. The command says whether it `installed` the binary, `replaced` one of another version, or found it `already at` this version. `bin_dir` is created if it does not exist. A third-party plugin that you put in `bin_dir` yourself is only checked for ownership and permissions. Compute plugins are also queried with `describe-provider`.

## 4. Launch or enroll your first Node

### Option A: Launch an AWS EC2 Node

Create `~/.config/kleya/config.toml` selecting `aws` as your default compute provider and pinning the Linux release binaries that EC2 instances fetch on first boot:

```toml
default_provider = "aws"

[capabilities]
enabled = ["nodes"]

[providers.aws]
region = "eu-west-1"
instance_type = "m8g.xlarge"
market = "spot"
ami_alias = "amazon-linux-2023-arm64"

[providers.aws.artifacts.arm64]
kleyad = { url = "https://releases.example.com/kleyad-aarch64", sha256 = "<64-hex-sha256>" }
kleya-noded = { url = "https://releases.example.com/kleya-noded-aarch64", sha256 = "<64-hex-sha256>" }
kleya = { url = "https://releases.example.com/kleya-aarch64", sha256 = "<64-hex-sha256>" }
```

For quick setup without IAM/KMS configuration, use **fingerprint enrollment**:

```bash
# 1. Validate the launch plan without creating EC2 resources
kleya launch --name dev --enrollment fingerprint --dry-run

# 2. Provision the EC2 instance (zero-ingress SG, encrypted root EBS, SSH masked)
kleya launch --name dev --enrollment fingerprint
```

Retrieve the Node's 64-hex composite BLAKE3 fingerprint out-of-band (for example via EC2 serial/SSM console by running `kleyad fingerprint --system-node`), then complete pairing:

```bash
kleya node enroll dev --fingerprint <64-HEX>
```

For zero-touch **automatic secret enrollment** (`--enrollment secret`, the default), configure a dedicated KMS key + single-role IAM instance profile, pin `kleya-enroll-aws` in `[providers.aws.artifacts.arm64]`, export `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`, and run:

```bash
kleya launch --name dev --wait-bootstrap
```

See the [Nodes Guide](nodes.md#aws-ec2-provisioning-kleya-node-aws) for exact IAM/KMS policies.

### Option B: Enroll a bare-metal Linux, macOS, or container Node

You need zero cloud provider plugins for non-cloud hosts. On the target machine:

```bash
# Start kleyad and kleya-noded (user-scoped or under systemd/launchd)
kleyad serve &
kleya-noded serve --readiness immediate &

# Print the host's iroh EndpointId and 64-hex composite BLAKE3 fingerprint
kleya daemon status
kleya daemon fingerprint
```

On your operator workstation, pair the host once:

```bash
kleya node enroll studio \
  --endpoint <64-HEX-ENDPOINT-ID> \
  --fingerprint <64-HEX-FINGERPRINT> \
  --node-kind macos
```

### Run commands on your paired Node

```bash
# Run a single command with separate stdout/stderr
kleya node exec dev -- uname -a

# Run an interactive coding harness over a PTY
kleya node harness dev --pty -- claude

# Open a login shell
kleya connect dev

# Copy a file to or from the Node (prefix the Node path with ':')
kleya node copy dev ./notes.md :
kleya node copy dev :build/out.tar.zst ./out.tar.zst --resume
```

## 5. Create and mount your first Space

A Space is a client-side-encrypted, sparse S3-backed filesystem mounted locally over loopback NFSv3 (no FUSE or kernel extensions required).

```bash
# 1. Initialize a Space (generates hybrid ML-DSA-65 + Ed25519 root key & master AEAD key)
kleya space init work \
  --bucket my-kleya-spaces \
  --region eu-west-1 \
  --author-name "Alice Example" \
  --author-email "alice@example.com"

# 2. Mount locally (defaults to ~/space/work) and attach a workspace
kleya space mount work --ws main

# 3. Inspect Space status and leased workspaces
kleya space status work
kleya space ws list work
```

Inside `~/space/work/`:
- `ws/main/` is your exclusively leased working tree (`jj` workspace and/or `git` worktree). Paths inside `ws/<ws>/` matching `.spaceignore` (such as `target/`, `node_modules/`, `*.local`, `.env.local`) stay strictly host-local (Slice 4) and are never uploaded.
- `artifacts/` is a publish-once content-addressed artifact store (`kleya space artifact publish/list/get`).
- `shared/` holds coordinated cross-host files.

### Attach the Space to a remote Node

You can attach a Space to an already-running Node, or launch and attach in a single command:

```bash
# Attach and mount on an existing paired Node (mints a bounded SpaceGrant + ML-KEM-768 wrapped subkeys)
kleya cap enable spaces --node dev
kleya space attach work --node dev --mountpoint /home/ec2-user/space/work --ws agent-1

# Or provision a new Node with Spaces enabled and attached in one pass
kleya launch --name worker --space work --ws agent-1 --connect
```

When finished:

```bash
kleya space unmount work
kleya terminate dev
```

`kleya terminate` unmounts the Spaces on the Node first, which stores their edits. If one does not confirm that, it keeps the Node and asks, also with `--yes`.

## 6. Update Kleya

Update `kleya` and every other Kleya release binary installed in `bin_dir` (`kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`):

```bash
kleya update --check   # preview the UpdatePlan without changing anything
kleya update           # confirm interactively and replace binaries
kleya update --yes     # non-interactive (for scripts)
```

Each binary is compared by its own version, so a command that was interrupted or a binary that was left behind is caught up by running `kleya update` again. Every new binary is downloaded, verified and tried before the first one is replaced, and `kleya` itself is replaced last. If the release lacks a binary you have installed, nothing is replaced and the command fails. Delete a binary you no longer want, and run it again.

Third-party plugins, `kleya-auth-*` among them, are not updated. The command names those it found.

Active `kleya-spaced` mounts are never killed during an update (`stage-only` on disk until unmounted).

Then update each paired Node, before you run any other command against it:

```bash
kleya node update dev                       # kleyad, then kleya-noded, from bin_dir
kleya node update dev --core-binary ./kleyad --binary ./kleya-noded
kleya cap update --node dev                 # update all enabled capabilities on dev
```

The files must be built for the Node, so a macOS workstation passes Linux files with both flags. The command waits up to four minutes for the Node to return. If the new `kleyad` does not work, the Node [goes back to the previous one](nodes.md#updating-revoking-and-terminating-nodes).

## Next steps

- Learn how the components fit together in [Architecture](architecture.md).
- Configure providers, capabilities, and credentials in [Configuration](configuration.md).
- Dive deeper into [Nodes](nodes.md), [Spaces](spaces.md), [Credentials](credentials.md), or the complete [CLI Reference](cli-reference.md).
