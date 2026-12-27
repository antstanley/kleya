# kleya

Kleya is a modular, post-quantum-secured platform for launching and controlling remote development **Nodes** and mounting encrypted, S3-backed distributed **Spaces** — built for both humans and coding agents.

All peer networking runs over outbound **iroh** QUIC tunnels managed by a single headless Core daemon (`kleyad`). SSH stays disabled on cloud Nodes, zero inbound ports are opened, and cloud compute provisioning and session authentication live in isolated, pluggable binaries.

> **Status:** `v0.1.0-rc.8` prerelease. Unix only (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`). Intel Macs and native Windows are out of scope (a signed WSL bridge is provided for Windows Credential Manager session grants).

## Architecture at a glance

![System architecture diagram showing an operator workstation running kleya CLI, kleyad Core, optional kleya-spaced with a local loopback NFSv3 mount, and short-lived Tier 2 plugins connecting over three outbound iroh QUIC tunnels (kleya/core/1, kleya/node/1, and kleya/space/1) to a remote Node running kleyad, kleya-noded, optional kleya-spaced, and boot-once kleya-enroll-aws, backed by Cloud APIs and encrypted S3 storage.](docs/assets/architecture.svg)

Kleya splits responsibilities cleanly across six focused binaries:

| Binary | Role |
|---|---|
| **`kleya`** | Unified human & agent CLI. Talks to local `kleyad` and capability daemons over owner-only `0600` Unix sockets, unlocks operator keyrings, and spawns short-lived Tier 2 plugins. Links zero `iroh`, EC2/SSM/IAM/KMS, S3, or NFS crates. |
| **`kleyad`** | Minimal, zero-cloud-SDK Core daemon. Owns the host's durable `Ed25519` + `ML-DSA-65` identity, single `iroh` QUIC endpoint, post-quantum `kleya/core/1` enrollment (`ML-KEM-768` + `BLAKE3-XOF`), and ALPN capability bus (`kleyad.sock` + `kleyad-streams.sock`). |
| **`kleya-noded`** | Tier 1 **Nodes** capability daemon (`kleya/node/1`). Runs on remote Linux, bare-metal, macOS, or container Nodes to serve `RemoteMachine` configuration, `RemoteJob` execution, interactive PTY/pipe `exec` & `harness`, external terminals, and resumable BLAKE3 file copy. |
| **`kleya-spaced`** | Tier 1 **Spaces** capability daemon (`kleya/space/1`). Mounts encrypted, sparse S3-backed workspaces over loopback NFSv3 (zero FUSE), manages `jj` workspaces and `git` worktrees, coordinates exclusive leases, and signs commits unattended with hybrid PQ attestations. |
| **`kleya-node-aws`** | Tier 2 compute provider plugin (`node-provider/v1` stdio JSON-RPC). Provisions Amazon Linux 2023 EC2 Nodes with encrypted root EBS, zero-ingress `kleya-service` security groups, `IMDSv2` required, and optional KMS secret enrollment. |
| **`kleya-enroll-aws`** | Tier 2 workload enrollment helper (`enroll-provider/v1` one-shot stdio JSON). Runs on AWS EC2 `--enrollment secret` Nodes to decrypt the one-time enrollment secret via `IMDSv2` + KMS `Decrypt`. |

Operator session auth for AWS IAM Identity Center (`aws-sso`) and STS `GetCallerIdentity` verification is linked into `kleya` via `kleya-auth-aws`, alongside built-in adapters (`gh`, `credsd`, `gcloud`, `az`, `op`, `ssh-agent`, macOS Keychain, Windows Credential Manager) and custom `kleya-auth-<name>` plugins.

See [Architecture](docs/architecture.md) for the complete trust-boundary and cryptographic model.

## Install

### Shell installer (recommended)

Install verified `kleya` and `kleyad` binaries directly from [`https://dl.kleya.dev`](https://dl.kleya.dev):

```bash
# Latest stable release
curl -fsSL https://dl.kleya.dev/install.sh | bash

# Latest prerelease (or include optional companions: spaces, nodes, aws, enroll-aws, all)
curl -fsSL https://dl.kleya.dev/install.sh | bash -s -- --pre --with spaces,aws
```

Installs into `~/.local/bin` (or `/usr/local/bin` as root; override with `--bin-dir`). `install.sh` contacts **only** `https://dl.kleya.dev`, requires `b3sum` and/or `cosign` (no SHA-256 fallback), verifies BLAKE3 digests against `blake3.sum` and Sigstore signatures when `cosign` is installed, and enforces glibc >= 2.34 on Linux (Amazon Linux 2023 floor).

### Manual download

Download signed archives and manifests from `https://dl.kleya.dev/releases/v<version>/` (also mirrored on [GitHub Releases](https://github.com/antstanley/kleya/releases)):

- `x86_64-unknown-linux-gnu`
- `aarch64-unknown-linux-gnu`
- `aarch64-apple-darwin`

Each binary has its own archive, `<package>-<target>.tar.xz`:

| Binary | Package |
|---|---|
| `kleya` | `kleya-cli` |
| `kleyad` | `kleya-daemon` |
| `kleya-noded` | `node-daemon` |
| `kleya-spaced` | `space-daemon` |
| `kleya-node-aws` | `kleya-node-aws` |
| `kleya-enroll-aws` | `kleya-enroll-aws` |

Releases up to `v0.1.0-rc.7` contain `kleya` alone. With those, build the other binaries from source.

Every release publishes `blake3.sum`, `SHA256SUMS` (with which EC2 Nodes check their binaries on first boot), and keyless Sigstore `.sigstore.bundle` signatures for every artifact. `kleya update`, `kleya cap enable`, and `kleya node provider enable` verify every downloaded archive against `blake3.sum` over TLS 1.3 (`X25519MLKEM768` preferred). See the full [Getting Started](docs/getting-started.md#2-install-kleya-and-kleyad) guide (or [`https://kleya.dev`](https://kleya.dev)) for manual `b3sum` + `cosign` verification instructions.

[`kleya update`](docs/getting-started.md#6-update-kleya) replaces `kleya` and every other one of these binaries in `bin_dir`. It does not cover `kleya-auth-*` or other third-party plugins, and it refuses a release that lacks a binary you have installed.

### From source

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya
cargo install --path crates/kleya-cli --locked
cargo install --path crates/kleya-daemon --locked
# Optional local capabilities and compute provider plugins:
cargo install --path crates/space-daemon --locked
cargo install --path crates/kleya-node-aws --locked
```

Requires Rust `1.100.1` (pinned in `rust-toolchain.toml`).

## Quickstart

```bash
# 1. Enable the Spaces capability and AWS compute provider plugin
kleya cap enable spaces
kleya node provider enable aws

# 2. Preview and launch an EC2 Node (after configuring ~/.config/kleya/config.toml)
kleya launch --name dev --dry-run
kleya launch --name dev --wait-bootstrap

# 3. Run commands, coding harnesses, file transfers, or an interactive shell
kleya node exec dev -- git --version
kleya node harness dev --pty -- claude
kleya node copy dev :build/out.tar.zst .
kleya connect dev

# 4. Initialize and mount an encrypted Space locally, or attach & mount it on a Node
kleya space init work --bucket my-kleya-spaces --region eu-west-1
kleya space mount work --ws main
kleya space attach work --node dev --mountpoint /home/ec2-user/space/work --ws agent-1

# 5. Clean up when done (releases reachable Space leases before terminating)
kleya terminate dev
```

For full setup instructions (including zero-setup `--enrollment fingerprint` and bare-metal/macOS Nodes), follow [Getting Started](docs/getting-started.md).

## Documentation

Browse the online documentation at [`https://kleya.dev`](https://kleya.dev) or read the guides directly in this repository:

| Guide | What it covers |
|---|---|
| [Getting Started](docs/getting-started.md) | Installing binaries, enabling capabilities & compute providers, launching your first AWS or bare-metal Node, creating & mounting your first Space, and updating |
| [Architecture](docs/architecture.md) | Core (`kleyad`), Tier 1 capability bus (`AF_UNIX`), Tier 2 stdio JSON-RPC plugins, and post-quantum security (`Ed25519` + `ML-DSA-65`, `ML-KEM-768`, `BLAKE3`, `ChaCha20-Poly1305`) |
| [Configuration](docs/configuration.md) | Config search order (TOML/YAML/JSON/JSONC), annotated `config.toml` & `[providers.aws]`, per-Space JSON config, and complete environment variable reference |
| [Nodes Guide](docs/nodes.md) | AWS EC2 provisioning, IAM/KMS secret vs. fingerprint enrollment, bare-metal/macOS/container Nodes, `RemoteMachine`, `RemoteJob`, PTY/pipe `exec` & `harness`, `TerminalAdapter`, resumable `copy`, and writing `kleya-node-<provider>` plugins |
| [Library Guide](docs/library.md) | One definition of skills, MCP servers and plugins for coding harnesses, and how to put it on Nodes |
| [Spaces Guide](docs/spaces.md) | S3/R2/Tigris/MinIO setup, loopback NFSv3 `init` & `mount`, `jj` workspaces & `git` worktrees, `.spaceignore` & local scratch, `/artifacts` & `/shared`, attaching to Nodes, commit signing & `verify-commit`, Space credentials, offline writes, epoch fencing (`75`), and quarantine recovery |
| [Credentials Guide](docs/credentials.md) | Session presets (`aws`, `github`, `agent`, `gcp`, `azure`, `cloudflare`, `git`), stored secrets (`kleya creds`), built-in providers, detached `kleya-session-v2` `mldsa65-ed25519` issuer pins, WSL bridge, and custom `kleya-auth-<name>` plugins |
| [CLI Reference](docs/cli-reference.md) | Authoritative reference for every `kleya` subcommand, flag, default, `--json` envelope, exit code (`0`–`130`), and daemon/helper binary entrypoint |
| [Troubleshooting](docs/troubleshooting.md) | Daemon & socket paths (`SUN_LEN` `/tmp/kleya-<uid>/` fallback), `bin_dir` trust checks, KMS enrollment errors, loopback NFSv3 mounts (macOS & Linux), and exit code `75` `LeaseFenced` recovery |
| [Docs Index](docs/README.md) | Full guide index including live AWS checks |

## Agent skill (optional)

If you drive `kleya` from a coding agent (Claude Code, Cursor, OpenCode, Codex), install the companion `using-kleya` skill so the agent uses `kleya` workflows natively instead of raw cloud CLIs:

```bash
curl -fsSL https://dl.kleya.dev/install-skill.sh | sh
# Or track the latest prerelease explicitly:
curl -fsSL https://dl.kleya.dev/install-skill.sh | sh -s -- --pre
```

The installer downloads from `https://dl.kleya.dev`, verifies the archive's BLAKE3 digest when `b3sum` is installed, and detects `~/.claude/`, `~/.cursor/`, `~/.config/opencode/`, `~/.agents/`, and `~/.codex/`. Pass `--target=claude,opencode` or `--target=all` after `sh -s --` to override, and `--version=<tag>` to select a specific release. Restart your agent after installing.

## Design specifications & contributing

- **Canonical specifications:** [`.specs/`](.specs/README.md) holds the formal repo-wide and per-package contracts (`core`, `cli`, `nodes`, `spaces`) and JSON Schemas.
- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) for the workspace layout, tooling, Tiger-style conventions, CI pipeline, and release process.
- **Agent onboarding:** See [ONBOARDING.md](ONBOARDING.md) for fresh contributor-agent sessions.

## License

Dual-licensed under `MIT OR Apache-2.0` per [`Cargo.toml`](Cargo.toml).
