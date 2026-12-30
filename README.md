# kleya

Kleya gives you and your coding agents remote machines to work on, without SSH, open ports or a VPN. It has three parts, and you use only those that you need:

- **[Nodes](docs/nodes.md)** are remote machines. Start one in AWS when you need it, or connect a Linux or Mac machine that you have. Then run commands, coding agents and builds on it from your own machine.
- **[Spaces](docs/spaces.md)** are encrypted folders that several machines share. You open the same repository on your laptop and on every Node. The files are stored in your own S3 bucket.
- **[Library](docs/library.md)** is one list of the skills, MCP servers and plugins that your coding agents should have. Kleya sets them up on your own machine and on your Nodes for Claude Code, Codex, OpenCode, Grok Build, Antigravity CLI, Kiro CLI and OMP.

All connections between your machines are encrypted, also against a future quantum computer. [Networking & Encryption](docs/networking.md) says how.

> **Status:** `v0.1.0-rc.9`, a prerelease. Kleya runs on Linux (`x86_64` and `aarch64`) and on Macs with Apple Silicon. It does not run on Intel Macs, or on Windows without WSL.

## Install

### Shell installer (recommended)

The installer checks what it downloads with [`b3sum`](https://github.com/BLAKE3-team/BLAKE3) or [`cosign`](https://github.com/sigstore/cosign), so install one of them first. Both are better: only `cosign` proves who made the release.

```bash
brew install b3sum cosign      # or: cargo install b3sum --locked

# Install the latest prerelease, with everything for Spaces and AWS
curl -fsSL https://dl.kleya.dev/install.sh | bash -s -- --pre --with spaces,aws
```

This puts `kleya` and the programs that it needs into `~/.local/bin`, or into `/usr/local/bin` if you are root. Choose another directory with `--bin-dir`. Only prereleases exist so far. Once there is a stable release, leave out `--pre` to get it.

On Linux you need glibc 2.34 or later, which Amazon Linux 2023 has.

[Getting Started](docs/getting-started.md#2-install-kleya-and-kleyad) lists all options, and says how to check the installer itself before you run it.

### Manual download

Get the archives from `https://dl.kleya.dev/releases/v<version>/` or from [GitHub Releases](https://github.com/antstanley/kleya/releases). They exist for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`.

Each program has an archive of its own, `<package>-<target>.tar.xz`:

| Program | Package | What it does |
|---|---|---|
| `kleya` | `kleya-cli` | The command that you use |
| `kleyad` | `kleya-daemon` | Runs in the background on every machine and connects them |
| `kleya-noded` | `node-daemon` | Runs on a Node, and starts your programs there |
| `kleya-spaced` | `space-daemon` | Runs wherever a Space is open |
| `kleya-node-aws` | `kleya-node-aws` | Lets `kleya` start Nodes in AWS |
| `kleya-enroll-aws` | `kleya-enroll-aws` | Helps a new AWS Node to pair with your machine |

Releases up to `v0.1.0-rc.7` contain `kleya` alone. With those, build the other programs from source.

Every file of a release has a BLAKE3 digest in `blake3.sum` and a Sigstore signature in `<file>.sigstore.bundle`. See [how to check them](docs/getting-started.md#manual-download--verification-blake3--sigstore).

### From source

You need Rust `1.100.1`, which `rust-toolchain.toml` selects.

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya
cargo install --path crates/kleya-cli --locked
cargo install --path crates/kleya-daemon --locked
# Only if you use Spaces, or Nodes in AWS:
cargo install --path crates/space-daemon --locked
cargo install --path crates/kleya-node-aws --locked
```

A Node in AWS downloads its programs from a release. With a `kleya` that you built yourself, [tell it where to find programs of the same commit](docs/nodes.md#binaries-on-first-boot).

### Update

[`kleya update`](docs/getting-started.md#6-update-kleya) replaces `kleya` and all the other programs in the table that you have installed.

## Quickstart

This starts a Node in AWS. You need an AWS account and a login that the AWS tools can use, for example after `aws sso login`. To use a machine that you have already, see [Connect your own machine](docs/getting-started.md#option-b-enroll-a-bare-metal-linux-macos-or-container-node).

```bash
# 1. Once: get the AWS plugin, and make the key and the role that new Nodes need.
#    The key costs about 1 US dollar a month. The command shows a plan and asks first
kleya node provider enable aws
kleya --region eu-west-1 node provider setup aws

# 2. Look at the plan, then start a Node. It costs money until you end it
kleya --provider aws --region eu-west-1 launch --name dev --dry-run
kleya --provider aws --region eu-west-1 launch --name dev

# 3. Use it: run a command, start a coding agent, fetch a file, open a shell
kleya node exec dev -- git --version
kleya node harness dev --pty -- claude
kleya node copy dev :build/out.tar.zst .
kleya connect dev

# 4. See how your Nodes and Spaces are
kleya status

# 5. End the Node
kleya --provider aws --region eu-west-1 terminate dev
```

To leave out `--provider` and `--region`, write them into [the configuration](docs/getting-started.md#option-a-launch-an-aws-ec2-node).

**Share a repository.** Make a Space, open it here, and start a Node that opens it too. This needs an [S3 bucket](docs/aws-setup.md#storage-for-spaces) that both can use:

```bash
kleya cap enable spaces
kleya space init work --bucket my-kleya-spaces --region eu-west-1
kleya space mount work --ws main
kleya --provider aws --region eu-west-1 launch --name worker --space work --ws agent-1
```

**Give your agents the same tools.** Write a [Library](docs/library.md#quick-start) once, check it, use it here, and put it on a Node that runs:

```bash
kleya library check team
kleya library use team
kleya library use data --project      # only in this project, and never in a commit
kleya library run data -- claude       # only for this session
kleya library attach team --node dev
```

[Getting Started](docs/getting-started.md) explains each step.

## How it fits together

![System architecture diagram showing an operator workstation running kleya CLI, kleyad Core, optional kleya-spaced with a local loopback NFSv3 mount, and short-lived Tier 2 plugins connecting over three outbound iroh QUIC tunnels (kleya/core/1, kleya/node/1, and kleya/space/1) to a remote Node running kleyad, kleya-noded, optional kleya-spaced, and boot-once kleya-enroll-aws, backed by Cloud APIs and encrypted S3 storage.](docs/assets/architecture.svg)

`kleyad` runs on your machine and on every Node, and makes the connections between them. Both sides only connect outwards, so no port has to be open. The other programs do one job each, and only `kleya-node-aws` uses your rights to start machines in AWS. See [Architecture](docs/architecture.md).

## Documentation

Read the guides at [`https://kleya.dev`](https://kleya.dev) or here:

| Guide | What it covers |
|---|---|
| [Getting Started](docs/getting-started.md) | Install Kleya, start or connect your first Node, make your first Space and Library, and update |
| [Nodes Guide](docs/nodes.md) | Nodes in AWS and your own machines, running programs and jobs, copying files, memory limits, updating and ending Nodes |
| [Spaces Guide](docs/spaces.md) | Making and opening a Space, working in it with several agents, commits, working offline, and getting edits back |
| [Library Guide](docs/library.md) | Skills, MCP servers and plugins for coding agents, on your machine and on Nodes |
| [AWS Setup](docs/aws-setup.md) | What Kleya makes in your AWS account, the permissions it needs, and how to remove it |
| [Credentials Guide](docs/credentials.md) | Giving programs on a Node a login or a secret |
| [Configuration](docs/configuration.md) | The configuration file, the files that Kleya keeps, and environment variables |
| [CLI Reference](docs/cli-reference.md) | Every command, option, default and exit code |
| [Troubleshooting](docs/troubleshooting.md) | Error messages, and what to do about them |
| [Architecture](docs/architecture.md) | The programs that Kleya consists of, and how they are kept apart |
| [Capabilities & Plugins](docs/capabilities.md) | Adding and removing parts of Kleya, and writing your own |
| [Networking & Encryption](docs/networking.md) | How machines find each other, and what is encrypted how |

## Agent skill (optional)

A coding agent can use `kleya` for you. Install the `using-kleya` skill, which teaches it the commands:

```bash
curl -fsSL https://dl.kleya.dev/install-skill.sh | sh -s -- --pre
```

The script installs the skill for the agents that it finds in your home directory: Claude Code (`~/.claude/`), Cursor (`~/.cursor/`), OpenCode (`~/.config/opencode/`), Codex (`~/.codex/`), and `~/.agents/`, which several agents read. To choose them yourself, add `--target=claude,opencode` or `--target=all`. `--version=<tag>` in place of `--pre` selects a release. If `b3sum` is installed, the script checks the BLAKE3 digest of the download. Restart your agent afterwards.

## Contributing

- [CONTRIBUTING.md](CONTRIBUTING.md) has the layout of the repository, the tools, the coding rules and the release process.
- [ONBOARDING.md](ONBOARDING.md) is a short introduction for coding agents that work on Kleya itself.
- [`.specs/`](.specs/README.md) has the specifications.

## License

Dual-licensed under `MIT OR Apache-2.0` per [`Cargo.toml`](Cargo.toml).
