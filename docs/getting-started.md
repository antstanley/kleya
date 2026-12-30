# Getting Started

This guide takes you from nothing to a remote machine that you and your coding agents can use. You install Kleya, start or connect a **Node**, share a repository through a **Space**, and give your agents the same tools with a **Library**. You can stop after any step: each part works without the next one.

- A **Node** is a remote machine. You start it in AWS, or connect a Linux or Mac machine that you have.
- A **Space** is an encrypted folder that several machines share. Its files are stored in your own S3 bucket.
- A **Library** is one definition of the skills, MCP servers and plugins for your coding agents. Kleya sets them up on your own machine and on your Nodes.

## 1. Prerequisites

- **Your machine:** Linux (`x86_64` or `aarch64`) with glibc 2.34 or later, or a Mac with Apple Silicon.
- **For Nodes in AWS:** an AWS account and a login that the AWS tools can use, for example after `aws sso login`, or through `AWS_PROFILE`. The region needs a default VPC, or you name a subnet with `subnet_id`.
- **For Spaces:** a bucket in AWS S3, Cloudflare R2, Tigris or MinIO, and credentials for it in the form that the AWS tools read. A Linux machine also needs `nfs-utils` (`nfs-common` on Debian and Ubuntu) and has to allow you `sudo` without a password, because only root can mount there.

## 2. Install `kleya` and `kleyad`

`kleya` is the command that you use. `kleyad` runs in the background and connects your machines. `kleya` starts it when it needs it.

### Release installer (recommended)

The installer checks each download with `b3sum` or `cosign`. Install at least one of them first:

```bash
brew install b3sum cosign       # both, with Homebrew
cargo install b3sum --locked    # or only b3sum, with Rust
```

With `cosign`, the installer also checks who signed the release. With `b3sum` alone, it checks only that the download is complete and unchanged, and prints a warning about that.

Then install Kleya:

```bash
# The latest prerelease
curl -fsSL https://dl.kleya.dev/install.sh | bash -s -- --pre

# The same, with the programs for Spaces and for Nodes in AWS
curl -fsSL https://dl.kleya.dev/install.sh | bash -s -- --pre --with spaces,aws

# One exact version
curl -fsSL https://dl.kleya.dev/install.sh | bash -s -- --version v0.1.0-rc.9
```

So far there are only prereleases, so without `--pre` or `--version` the installer finds nothing and stops.

| Option | Meaning |
|---|---|
| `--pre` | Install the latest prerelease. Not together with `--version` |
| `--version <tag>` | Install this version, for example `v0.1.0-rc.9` |
| `--with <list>` | Also install other programs, separated by commas: `spaces` (`kleya-spaced`), `nodes` (`kleya-noded`), `aws` (`kleya-node-aws`), `enroll-aws` (`kleya-enroll-aws`) or `all` |
| `--bin-dir <dir>` | Where to install. Default: `~/.local/bin`, or `/usr/local/bin` as root |
| `--dry-run` | Show what would be installed, and download no program |

The installer downloads only from `https://dl.kleya.dev`.

> Releases up to `v0.1.0-rc.7` contain `kleya` alone. With those, [build](#build-from-source) `kleyad` and the other programs from source.

#### Verify `install.sh` before running it

```bash
VERSION=v0.1.0-rc.9
curl -fsSLO "https://dl.kleya.dev/releases/${VERSION}/install.sh"
curl -fsSLO "https://dl.kleya.dev/releases/${VERSION}/install.sh.sigstore.bundle"
cosign verify-blob \
  --bundle install.sh.sigstore.bundle \
  --certificate-identity "https://github.com/antstanley/kleya/.github/workflows/release.yml@refs/tags/${VERSION}" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  install.sh
bash install.sh --version "${VERSION}" --with spaces,aws
```

### Manual download & verification (BLAKE3 + Sigstore)

The files of a release are at `https://dl.kleya.dev/releases/v<version>/` and on [GitHub Releases](https://github.com/antstanley/kleya/releases). `<target>` is `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` or `aarch64-apple-darwin`:

| File | What it is |
|---|---|
| `kleya-cli-<target>.tar.xz` | `kleya`, the command |
| `kleya-daemon-<target>.tar.xz` | `kleyad`, which connects your machines |
| `space-daemon-<target>.tar.xz` | `kleya-spaced`, for Spaces |
| `node-daemon-<target>.tar.xz` | `kleya-noded`, for a machine that is to be a Node |
| `kleya-node-aws-<target>.tar.xz` | `kleya-node-aws`, which starts Nodes in AWS |
| `kleya-enroll-aws-<target>.tar.xz` | `kleya-enroll-aws`, which a Node in AWS uses to pair |
| `<program>-{x86_64,aarch64}-unknown-linux-gnu` | The Linux programs without an archive. Nodes in AWS download these |
| `blake3.sum`, `<file>.blake3` | BLAKE3 digests |
| `SHA256SUMS` | SHA-256 digests, with which Nodes in AWS check their programs |
| `<file>.sigstore.bundle` | The signature of a file |
| `using-kleya.skill`, `install-skill.sh` | The [skill for coding agents](../README.md#agent-skill-optional) and its installer |

Check an archive before you unpack it. First check the signatures, then the digests:

```bash
VERSION=v0.1.0-rc.9
TARGET=aarch64-apple-darwin
BASE="https://dl.kleya.dev/releases/${VERSION}"

curl -fsSLO "${BASE}/blake3.sum"
curl -fsSLO "${BASE}/blake3.sum.sigstore.bundle"
cosign verify-blob \
  --bundle blake3.sum.sigstore.bundle \
  --certificate-identity "https://github.com/antstanley/kleya/.github/workflows/release.yml@refs/tags/${VERSION}" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  blake3.sum

for archive in "kleya-cli-${TARGET}.tar.xz" "kleya-daemon-${TARGET}.tar.xz"; do
  curl -fsSLO "${BASE}/${archive}"
  curl -fsSLO "${BASE}/${archive}.sigstore.bundle"
  cosign verify-blob \
    --bundle "${archive}.sigstore.bundle" \
    --certificate-identity "https://github.com/antstanley/kleya/.github/workflows/release.yml@refs/tags/${VERSION}" \
    --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
    "${archive}"
done
grep -F -e "  kleya-cli-${TARGET}.tar.xz" -e "  kleya-daemon-${TARGET}.tar.xz" blake3.sum | b3sum -c
```

### Build from source

You need Rust `1.100.1`, which `rust-toolchain.toml` selects.

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya

# On your own machine
cargo install --path crates/kleya-cli --locked
cargo install --path crates/kleya-daemon --locked

# If you use Spaces, or Nodes in AWS
cargo install --path crates/space-daemon --locked
cargo install --path crates/kleya-node-aws --locked

# Only on a machine that is to be a Node
cargo install --path crates/node-daemon --locked
```

> **Where the programs have to be.** `kleya` starts the other programs only from the directory that it is in itself, or from the one that `capabilities.bin_dir` in the configuration names. The directory and the programs must belong to you or to root, must not be symlinks, and nobody else may have the right to change them (`chmod 755` is fine). Otherwise `kleya` [refuses them](troubleshooting.md#trusted-bin_dir-and-plugin-permission-errors).

### Check that it works

```bash
kleya --version
kleya daemon status
```

The second command prints `stopped`, or `running` with the ID of this machine. Both are fine. `kleyad` starts when a command needs it. On your own machine it ends by itself after 15 minutes without anything to do.

## 3. Enable capabilities and compute providers

Skip what you do not need, and what you have installed with `--with`:

```bash
kleya cap enable spaces              # for Spaces: installs kleya-spaced
kleya node provider enable aws       # for Nodes in AWS: installs kleya-node-aws

kleya cap list                       # what is installed and what runs
kleya node provider list
```

`enable` downloads the program from the release of your `kleya`'s version, checks its digest, and tries it before it puts it in place. It then says whether it `installed` the program, `replaced` another version, or found it `already at` this version. A plugin from somebody else has to be in the directory already: `enable` then checks who owns it and who may change it.

A Library needs nothing here. `kleya` and the Node have what it takes.

## 4. Launch or enroll your first Node

### Option A: Launch an AWS EC2 Node

**1. Write down your choices** in `~/.config/kleya/config.toml`, so that you need not repeat them:

```toml
default_provider = "aws"

[providers.aws]
region = "eu-west-1"
instance_type = "m8g.xlarge"
market = "spot"
```

`m8g.xlarge` and `spot` are also what you get if you leave them out. A spot instance costs less, but AWS can take it back at any time. Use `market = "on-demand"` if that must not happen.

**2. Prepare your AWS account**, once for each region:

```bash
kleya node provider setup aws
```

This makes a KMS key and an IAM role, with which a new Node proves to your machine that it is the right one. It shows a plan and asks before it changes anything. The key costs about 1 US dollar a month. See [AWS Setup](aws-setup.md) for what it makes and which permissions you need.

**3. Launch the Node:**

```bash
kleya launch --name dev --dry-run    # shows the plan and starts nothing
kleya launch --name dev
```

The command waits until the Node is paired and ready, for at most 15 minutes, and tells you what it waits for. From then on the Node costs money, until you [end it](#end-the-node).

The Node downloads its programs from the release of your `kleya`. If you built `kleya` yourself, [name programs of the same commit](nodes.md#binaries-on-first-boot).

#### Without a KMS key and an IAM role

If you cannot make these in your account, pair the Node by hand:

```bash
kleya launch --name dev --enrollment fingerprint
```

The Node has a fingerprint of 64 characters. Read it on the Node itself, not through `kleya`: open the EC2 serial console or an SSM session, and run `kleyad fingerprint --system-node` there. Then pair:

```bash
kleya node enroll dev --fingerprint <64-HEX>
```

### Option B: Enroll a bare-metal Linux, macOS, or container Node

You need no cloud account for this. Install `kleya`, `kleyad` and `kleya-noded` on the machine that is to be the Node (`--with nodes`), and run there:

```bash
kleyad serve &
kleya-noded serve --readiness immediate --state-dir ~/.config/kleya/nodes &
```

`--state-dir` is where `kleya-noded` keeps its own files. Without it, it uses `/var/lib/kleya/nodes`, which only root can make. When both programs run, ask for the two values that you need to pair:

```bash
kleya daemon status         # prints endpoint=<64-HEX-ENDPOINT-ID>
kleya daemon fingerprint    # prints the fingerprint
```

Then pair with it, once, on your own machine:

```bash
kleya node enroll studio \
  --endpoint <64-HEX-ENDPOINT-ID> \
  --fingerprint <64-HEX-FINGERPRINT> \
  --node-kind macos
```

`--node-kind` is `macos`, `container` or `bare-metal`, which is the default and right for any other Linux machine. The two machines find each other, also if both are behind a router.

Programs that you start with `&` are gone after a restart. For a Node that you want to keep, run both under systemd or launchd.

### Run commands on your paired Node

```bash
# See how this machine and all Nodes are
kleya status

# Run one command
kleya node exec dev -- uname -a

# Start a coding agent
kleya node harness dev --pty -- claude

# Open a shell
kleya connect dev

# Copy a file to the Node, and one back. A path on the Node starts with ':'
kleya node copy dev ./notes.md :
kleya node copy dev :build/out.tar.zst ./out.tar.zst
```

A Node in AWS already has Claude Code and Codex. On your own machine, you install the agents that you want.

**Give the agent a login.** Store it once on your own machine, and send it along when you start the agent:

```bash
claude setup-token                 # prints a token
kleya creds store agent            # paste it here
kleya node harness dev --pty --preset agent -- claude
```

Kleya asks before it sends the token. Programs on the Node can read and keep it: see [Secrets for one program](credentials.md#secrets-for-one-program). To send it to new Nodes for some hours without a question, run [`kleya creds approve agent`](credentials.md#approving-secrets-in-advance).

### Give your agents a Library

Without a Library, you set up skills and MCP servers again for every coding agent on every machine. With one, you write them down once. This is a small Library with one MCP server, in `~/.config/kleya/libraries/team/library.toml`:

```toml
version = 1
name = "team"

[mcp.issues]
command = "npx"
args = ["-y", "@example/issues-mcp@2.1.0"]
```

`@example/issues-mcp` stands for a server that you use. Check the Library, use it on your own machine, and put it on a Node:

```bash
kleya library check team                 # shows what is in it, and changes nothing
kleya library use team                   # for the agents on this machine
kleya library attach team --node dev     # for the agents on the Node
kleya library status
```

Kleya writes the server into the settings of Claude Code, Codex, OpenCode, Grok Build, Antigravity CLI, Kiro CLI and OMP, and leaves your own settings there alone. Restart an agent that is already running. `kleya library use --none` brings back what you had on this machine. With `--project`, only the project that you are in gets the Library.

The [Library Guide](library.md) shows how to add skills, plugins and credentials.

### End the Node

```bash
kleya terminate dev    # ends the Node and deletes its disk
```

If a Space is open on the Node, `kleya terminate` closes it first, so that the edits and commits in its workspaces are stored. Stashes are lost, because they [stay on the Node](spaces.md#what-stays-on-a-host). If it is not certain that all edits are stored, the command keeps the Node and asks you, also with `--yes`.

## 5. Create and mount your first Space

You need a bucket. To let `kleya` make one in AWS that your Nodes can use as well, run `kleya node provider setup aws --space work`. It prints the `kleya space init` command that fits. See [Storage for Spaces](aws-setup.md#storage-for-spaces). **If the bucket is new, wait 15 minutes** before you run `init`: S3 can need that long until it keeps old versions of files everywhere.

```bash
# Make the Space. The name and email address are for the commits made in it
kleya space init work \
  --bucket my-kleya-spaces \
  --region eu-west-1 \
  --author-name "Alice Example" \
  --author-email "alice@example.com"

# Open it at ~/space/work, with a workspace called main
kleya space mount work --ws main

# Look at it
kleya space status work
kleya space ws list work
```

`init` makes a key and writes it to `~/.config/kleya/spaces/work.key`. **Keep a copy of this file in a safe place.** Without it nobody can open the Space as its owner, and there is no way to restore it.

The workspace is still empty, and `mount` says so. To make the first commit in it, or to bring a project that you have, go on with [Begin with `jj`](spaces.md#begin-with-jj).

In `~/space/work/` you find:

- **`ws/main/`**, your workspace. Work in it as in any folder, with `git` or `jj`. Only one machine at a time can change a workspace, so give each machine and each agent one of its own. Build folders such as `target/` and `node_modules/`, and files such as `.env.local`, stay on this machine and are never uploaded.
- **`artifacts/`**, for finished files. Put one there with `kleya space artifact publish`. Nobody can change it afterwards.
- **`shared/`**, for files that are the same on every machine. In `shared/claims/`, agents can [claim tasks](spaces.md#claiming-tasks-in-sharedclaims), so that no two do the same one.

### Attach the Space to a remote Node

Launch a Node with the Space, and open a shell in a workspace of its own:

```bash
kleya launch --name worker --space work --ws agent-1 --connect
```

Or open the Space on a Node in AWS that runs already. The Node needs `kleya-spaced`, which the first command brings if your machine has the same operating system and processor type as the Node:

```bash
kleya cap enable spaces --node dev
kleya space attach work --node dev --ws agent-1
```

On a machine of your own, `attach` cannot start `kleya-spaced`. [Start it there first](nodes.md#a-space-on-your-own-machine).

The Node can read the whole Space, but change only the workspaces that you name with `--ws`. The Space is at `~/space/work` there. After 24 hours the Node loses access, unless you attach it again. `--grant-ttl-hours` sets another time.

## 6. Update Kleya

**First save your work on the Nodes.** After the update of your machine, a Node takes no command but `kleya node update` until it has the same version, and that ends every program that `kleya` has started there. End your agents and jobs, and run `kleya space ws flush` for each workspace. If you want to replace a Node by a new one, run `kleya terminate` before the update.

Then update `kleya` and all the other programs of Kleya that are installed on this machine:

```bash
kleya update --check   # shows what would change
kleya update           # asks, then updates
kleya update --yes     # does not ask, for scripts
```

- **All or nothing.** Every new program is downloaded, checked and tried before the first one is replaced. If the release lacks a program that you have installed, nothing is replaced and the command fails. Delete the program if you no longer need it, and run the command again.
- **If it was interrupted,** run `kleya update` again. It updates what is left.
- **Open Spaces stay open.** They go on with the old `kleya-spaced`, and use the new one after you unmount and mount them again. The old `kleyad` then runs on too, so run `kleya daemon stop` before you update a Node. If a command needs the new one before that, [the error says so](troubleshooting.md#kleya-spaced-of-space--is-of-build--exit-74).
- **Plugins from others** are not updated, and neither is any `kleya-auth-*`. The command names those that it found.

**Then update each Node**, before you run any other command on it. A Node and your machine need the same version:

```bash
kleya node update dev
```

This sends `kleyad` and `kleya-noded` from your machine to the Node, so they have to be built for it. If your machine is a Mac and the Node runs Linux, download [the Linux files](#manual-download--verification-blake3--sigstore) of the same release, and name them:

```bash
kleya node update dev --core-binary ./kleyad --binary ./kleya-noded
```

The command waits up to four minutes for the Node to come back. If the new `kleyad` does not work, the Node [goes back to the previous one](nodes.md#updating-revoking-and-terminating-nodes).

If the Node has Spaces, it also needs the new `kleya` and `kleya-spaced`. The first command makes the Node download them, with the version that your machine has now. This works from every machine, also from a Mac. An open Space goes on with the old program until you close it on the Node and attach it again, with the same options as before:

```bash
kleya node exec dev -- kleya update --yes --version v0.1.0-rc.9
kleya node exec dev -- kleya space unmount work
kleya space attach work --node dev --ws agent-1
```

If the Node cannot download the files, launch it again instead.

If several machines share a Space, begin with the one that has its root key. [Update the hosts of a Space](spaces.md#update-the-hosts-of-a-space) says why, and what happens on a machine that is still old.

## Next steps

- [Nodes](nodes.md): larger machines, jobs, memory limits, and more about your own machines
- [Spaces](spaces.md): several agents on one repository, working offline, and getting edits back
- [Library](library.md): skills, plugins and credentials for your coding agents
- [Credentials](credentials.md): logins and secrets for programs on a Node
- [Configuration](configuration.md) and [CLI Reference](cli-reference.md): every setting and every command
- [Troubleshooting](troubleshooting.md): what an error message means
- [Architecture](architecture.md): how the parts work together
