# kleya

Kleya launches short-lived development boxes for coding agents. By default a persistent Linux service connects back to the CLI over iroh. SSH stays disabled. Run jobs, stream a harness over pipes or a PTY, or create a session in a terminal of your choice.

**On this branch**, build from source and follow the [service setup guide](docs/remote-service.md) to pin a Linux executable and configure enrollment. The published rc.4 installer predates service mode. For the previous template workflow, use `kleya launch --ssh`.

> **Status:** v0.1.0-rc.7 prerelease. Unix only. Releases are built for Linux on x86_64 and aarch64 and for macOS on Apple silicon; Intel Macs are not supported. Windows is out of scope.

**Provider support.** kleya is built around a provider-neutral `CloudCompute` port in `kleya-core`. Cloud-specific code lives in adapter crates (`kleya-aws`, and any future siblings) that depend only on `kleya-core` — adding a new provider is a new crate, not a refactor of the binary. **The only adapter shipped in v0.1 is AWS EC2** (Amazon Linux 2023, ARM or x86); the design and tradeoffs of the port are documented in [`.specs/04-provider-port.md`](.specs/04-provider-port.md). The rest of this README assumes the AWS adapter; sections that are adapter-specific are marked accordingly.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.

The AWS profile order is `--profile`, `KLEYA_PROFILE`, nonblank `AWS_PROFILE`, then a non-default file profile. With no selection, the SDK resolves its own defaults. The file value `default` leaves SDK behavior intact. A blank selected file value is invalid. If AWS_PROFILE is present but empty or whitespace-only, skip it when considering the file. If that leaves no selection, explicitly pass the named default profile to both SDK loaders. An unset AWS_PROFILE with no selection leaves the SDK override unset. For example, use `kleya --profile sandbox list` or `KLEYA_PROFILE=default kleya list`.

Use `kleya --help` to discover commands and `kleya template update --help` for action-specific guidance. Help works before configuration and AWS setup.

Scripts reading diagnostics from stdout should now capture stderr. Kleya writes result payloads to stdout. Both list commands emit one JsonList document under `--json`, including on empty results. Diagnostics and confirmation prompts go to stderr. Log format affects diagnostics only.
A successful `launch --dry-run` writes a single plan line to stdout regardless of verbosity. A failure before result generation leaves stdout empty. Output from an attached SSH process belongs to SSH.

## Prerequisites

**Only for legacy SSH attachment**

- The `ssh` binary on your `PATH` (kleya `exec`s it for `connect`).
- `tmux` on the **remote** instance (installed by the bootstrap script).

**AWS adapter (the only provider in v0.1):**

- An AWS account with:
  - Working credentials reachable through the SDK default chain (env vars, profile, IAM Identity Center cached token, `aws login` console credentials, `credential_process` helper, web-identity OIDC, or IMDS — see [`.specs/11-credentials-and-sso.md`](.specs/11-credentials-and-sso.md)). Authentication happens outside kleya (`aws sso login`, `aws login`, `aws configure`, etc.).
  - A **default VPC** in the region you launch into.
  - For legacy provisioning, permission to call `ec2:*` for templates, instances, security groups, key pairs, and `ssm:GetParameter` for the AL2023 AMI alias.

## Install

### One-liner (recommended)

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/antstanley/kleya/releases/download/v0.1.0-rc.7/kleya-cli-installer.sh | sh
```

Installs `kleya` to `~/.cargo/bin/` (or `~/.local/bin/`, whichever is on your PATH). On Linux, the installer of the releases after `v0.1.0-rc.5` needs glibc 2.34 or newer, which Amazon Linux 2023 has. Earlier installers need 2.35 and refuse Amazon Linux 2023.

Once installed, `kleya update` moves it to the newest release and `kleya remote update BOX` moves a box's service to match. See [Update Kleya and the service on a box](docs/remote-service.md#update-kleya-and-the-service-on-a-box).

### Manual download

Grab the right tarball from [the releases page](https://github.com/antstanley/kleya/releases) for your target:

- `kleya-cli-x86_64-unknown-linux-gnu.tar.xz`
- `kleya-cli-aarch64-unknown-linux-gnu.tar.xz`
- `kleya-cli-aarch64-apple-darwin.tar.xz`

Each tarball contains a single `kleya` binary. A matching `.sha256` checksum file is published alongside each tarball; `sha256.sum` aggregates all of them. From the release after `v0.1.0-rc.4` on, `blake3.sum` lists a BLAKE3 digest for every file of the release. `kleya update` accepts a download only by that digest.

### From source

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya
cargo install --path crates/kleya-cli --locked
```

Requires the workspace toolchain (Rust 1.100.1; `rust-toolchain.toml` pins it).

## Quickstart

After [setting up the release and enrollment](docs/remote-service.md), run these commands from the same local account.

```sh
kleya launch --name dev --dry-run
kleya launch --name dev --wait-bootstrap
kleya remote exec dev -- git --version
kleya remote harness dev --pty -- claude
kleya remote copy dev :build/out.tar.zst .
kleya connect dev
kleya terminate dev
```

The [local daemon](docs/remote-service.md#local-connection-daemon) keeps service connections warm between commands. Inspect it with `kleya daemon status` or close idle connections with `kleya daemon stop`.

Use `--machine FILE` and `--remote-job FILE` at launch or `kleya remote configure` and `kleya remote apply` later. A direct harness ends on disconnect. See [external terminals](docs/remote-service.md#optional-external-terminals) for persistent sessions.

### Legacy SSH quickstart

```bash
# 1. Launch a zero-config spot instance and wait for it to be reachable
kleya launch --ssh --connect

# 2. Once you're in, work happens on the remote box. Detach with Ctrl-b d.

# 3. Re-attach from another terminal
kleya connect <name>     # the name printed at launch

# 4. List your kleya-managed instances
kleya list

# 5. Tear it down
kleya terminate <name>
```

`kleya launch --ssh --connect` waits for SSH to come up, waits for cloud-init to finish (so you land on a fully bootstrapped box), and then `exec`s ssh + `tmux new-session -A`. The named tmux session means subsequent `kleya connect <name>` calls reattach to the same session.

## Commands

Cloud operations use the CloudCompute port. AWS EC2 is the only shipped adapter.

### `kleya launch --ssh`

Launches a spot (default) instance from a template.

```
kleya launch --ssh [--template <name>] [--name <name>]
             [--instance-type <type>] [--market spot|on-demand]
             [--connect] [--wait-bootstrap] [--no-wait-bootstrap]
             [--dry-run] [--regenerate-key]
```

| Flag | Meaning |
|---|---|
| `--template <name>` | Select a provider template by name. Launch creates a missing template using global defaults and configured tags. |
| `--name <name>` | Tag the instance with this human-readable name. Auto-generated if omitted (`kleya-<adj>-<animal>`) |
| `--instance-type <t>` | Override the template's instance type (e.g. `m7g.xlarge`, `t4g.medium`) |
| `--market spot\|on-demand` | Spot sets request options. On-demand leaves template market options in effect. |
| `--connect` | After SSH is reachable, wait for cloud-init and `exec` ssh. Implies `--wait-bootstrap` unless overridden |
| `--wait-bootstrap` | Wait up to 15 minutes for cloud-init over SSH. Ctrl-C stops the local wait and leaves the instance running. |
| `--no-wait-bootstrap` | Opt out of the cloud-init wait when `--connect` is set (TCP-22 only) |
| `--dry-run` | Resolve the AMI and print one plan line on stdout without provisioning, independent of the log filter. |
| `--regenerate-key` | Replace an orphaned provider key when the local key is missing |

For an existing template, Kleya reads its default version with `ec2:DescribeLaunchTemplateVersions`, including during dry-run. The template key takes precedence over the configured default. Launch reconciles this key and passes the same name to EC2 and the instance tag. Check the selected key before using `--regenerate-key`.

### `kleya list`

Lists instances tagged `kleya:managed=true`. Both list commands use a versioned JSON object with `version` and `items`. Tracing goes to stderr.

```
kleya list [--json]
```

### `kleya connect`

A managed name or instance ID selects the box. Service attachment opens a login shell over iroh and requires a terminal and local trust record. The options below other than `--instance-id` apply only to SSH. Legacy attachment needs public DNS and either a valid key tag or a managed legacy template tag for key fallback.

```
kleya connect <name> [--print] [--no-tmux] [--tmux-session <s>] [--instance-id <id>]
```

| Flag | Meaning |
|---|---|
| `--print` | Print the ssh argv and exit; don't actually connect |
| `--no-tmux` | Skip the `tmux new-session -A` wrapper |
| `--tmux-session <s>` | Override the configured tmux session name |
| `--instance-id <id>` | Resolve by the provider's native instance id instead of name. AWS adapter accepts `i-…`. Key resolution still applies. |

#### Forwards and directory copies

```sh
kleya connect box -L 8080:localhost:80 -R /tmp/remote.sock:/tmp/local.sock --print
kleya launch --ssh --connect --forward-path './my project:~/project'
```

Repeat options as needed. Use bracketed IPv6 and ports 1–65535. Bare listeners bind to 127.0.0.1. Specify a bind address explicitly for wider access. Forwards end with SSH. Use `--print` on connect to inspect the SSH command on stdout and copy order on stderr without transferring anything. Explicit launch options require attachment and exclude dry-run.

```toml
[ssh.forward]
port = [{ direction = "local", listen = "8080", connect = "[::1]:80" }]
path = [{ local = "~/work:src", remote = "~/work", mode = "rsync-push" }]
```

Configured entries run first. Use config for directory names with colons. Avoid duplicate listeners or destinations and raw forwarding flags in extra_args. Each copy needs rsync with protected argument support on both hosts. The embedded bootstrap installs rsync on new boxes. Copies merge directory contents without deleting unrelated files. Failure stops attachment and later copies. Earlier changes remain.

#### Opt-in session credentials

Verify the destination independently first. Enable support when **creating** the embedded template. Existing templates, boxes and custom scripts stay as they are.

```toml
[bootstrap]
enable_credential_forwarding = true

[ssh.credentials]
github = false
delivery = "env-only"
```

```sh
kleya connect box --creds github,agent --no-creds aws --print
kleya launch --ssh --template session-ready --connect --creds github
```

All seven presets default off. Repeat either flag or use commas. Preview prints only the SSH command on stdout and reports selected presets and delivery on stderr. Git previews omit SSH agent forwarding. Kleya adds `-A` at execution only after approval and agent verification. Explicit launch options require `--connect` without dry-run. Grants require a managed target, no raw SSH options and interactive approval of the box and each source identity. Kleya uses the instance key without local SSH configuration for session setup and credential-bearing SSH. Provisioning profiles never select remote credentials.

### Choose session providers

Bind each preset to a local source in your Kleya configuration. These names are public and visible in `config show`. Keep all secrets out of the file. Binding a source never turns on a preset.

```toml
[ssh.credential_sources]
aws = { provider = "credsd", selector = "dev-readonly", identity = "111122223333/Developer" }
github = { provider = "gh", selector = "github.com", identity = "alice" }
gcp = { provider = "gcloud", selector = "alice@example.com", identity = "alice@example.com" }
agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }
```

Preview with `kleya connect box --creds github,aws --print`. Remove `--print` to confirm the destination and identities in a terminal. Use `--no-creds aws` to disable an inherited grant. For migration, an existing absolute `KLEYA_SESSION_PROVIDER` still overrides all bindings using the [external protocol](.specs/11-credentials-and-sso.md#session-provider-contract). Unset it when ready to switch. A rejected source stops attachment. There is no automatic fallback.

- **Git** uses `ssh-agent` with selector `current`. Load a single key. Confirm its SHA256 fingerprint and choose the exact author and committer fields from global Git settings. This is the Git default. Agent forwarding lets the destination request signatures during the attachment.
- **GitHub** uses a recent `gh` with `auth token --no-refresh --user` and curl. Without a binding, github.com needs one account in the GitHub CLI account index. Use a keyring-backed account. An inline token in the github.com index requires an explicit binding. The API must confirm the login and return a token expiration header. Ordinary non-expiring tokens fail.
- **AWS** uses either `aws-sso` with a named IAM Identity Center profile and an existing login, or `credsd` with a named daemon entry. Follow the [AWS installation guide](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-credsd-install.html) for Linux or Apple Silicon macOS. Native AWS CLI integration is in developer preview. Kleya uses the [credential-process interface](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-credsd-credential-process.html) of the installed `creds` client. Confirm the exact account and assumed role name returned by STS, including any Identity Center role prefix and suffix. The verification endpoint is commercial AWS us-east-1. Provisioning profiles remain independent.
- **Google Cloud** uses `gcloud` and curl. Bind the same signed-in email for selector and identity. Google token introspection must confirm a verified email and expiry.
- **Azure** uses `az` with a versioned Azure Key Vault secret URI. Use the active cloud's vault suffix, the 32-hex-digit secret version and the expected `tenant-id/client-id` (two hyphenated GUIDs). Store a dedicated signed grant as described below.

#### Dedicated session items

For any preset except Git, bind `op` to `account-id/vault-id/item-id` (three 26-character IDs) with a dedicated field labelled `kleya-<preset>`. Use an existing [manual 1Password CLI session](https://developer.1password.com/docs/cli/sign-in-manually/) with `OP_SESSION` or `OP_SESSION_<account-id>`. Among built-in provider tools, only `op` receives those variables. Alternatively, select a single label (1–128 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit) with one of these providers.

- `macos-keychain` reads a generic password with service `dev.kleya.session.<preset>` and account equal to the label.
- `windows-credential-manager` reads a generic credential under `Kleya/session/<preset>/<label>` via the [signed WSL bridge](tools/windows-session/README.md).

These stores and Azure Key Vault take an isolated UTF-8 JSON [SessionGrant](.specs/11-credentials-and-sso.md#session-provider-contract). Require your trusted issuer to sign only short-lived, non-refreshable grants after verifying the exact principal, expiry and permissions. Use the 32-hex-digit token ID for Cloudflare and a scoped token. For agent access the issuer must authorize exactly one supported variable for the subject.

Pin the issuer's raw 1,984-byte `mldsa65-ed25519` public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key) as base64 in `~/.config/kleya/session/<preset>.pub` independently of the item. Install the issuer's detached 3,373-byte base64 composite signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) in `<preset>.sig` alongside it for each rotation. Both signature halves must verify. The signed bytes are compact UTF-8 JSON without a final newline, in the following order, with value keys sorted lexicographically and no ASCII escaping of Unicode. Keep the signing keys at the issuer. Never sign a made-up expiry for a permanent token.

```json
["kleya-session-v2","agent","macos-keychain","dev-assistant",{"identity":"alice","verified":true,"expires":1893456000,"values":{"OPENAI_API_KEY":"synthetic-example"}}]
```

Only the final object goes in the item. A missing signature, changed item or unknown expiry prevents delivery. Tools are resolved through trusted local PATH entries. Keep the CLI config and issuer pins private to the local user.

The embedded helper checks SSH environment support and runs as the login user. The default sends values in the SSH session environment without a credential file. To retain values, explicitly choose `delivery = "env-file"` and confirm persistence on each attachment. The helper stores `~/.kleya-session/environment.json` with mode 0600. Turning off all presets clears saved grants on the next attachment. A replacement clears the old file after all confirmations, even if the provider then fails to issue new grants. Cleanup failure stops attachment. Existing processes may retain old values. Reattaching to tmux leaves existing shells unchanged. Start a new session or use `--no-tmux` for fresh values. Authorization may expire during use. Termination does not verify erasure or revoke external grants.

### `kleya terminate`

```
kleya terminate <name> [--yes]
```

Confirms interactively unless `--yes` is passed. Name lookup filters for managed instances. Direct ID termination does not check management tags.

### `kleya template`

Templates capture provider-specific launch configuration so `kleya launch --ssh --template <n>` is a one-shot. On the AWS adapter these map to EC2 Launch Templates.

```
kleya template create --name <n> [--ami ami-...] [--instance-type <t>] [--key-name <k>] [--user-data <path>]
kleya template update --name <n> [...same flags...]
kleya template list [--json]
kleya template delete <name> [--yes]
```

The `--ami` flag is AWS-adapter-specific; other adapters expose their own equivalent (machine image, machine type, project / zone, …).

### `kleya config`

```
kleya config show       # print file values and defaults as TOML before CLI overrides
kleya config path       # print the path of the file that was actually loaded (or "<defaults; no file loaded>")
```

### `kleya update`

```bash
kleya update [--check] [--yes] [--version <v>] [--pre]   # alias: kleya upgrade
kleya remote update <box> [--binary <file>]
```

`kleya update` replaces this `kleya` with the newest release after showing both versions and asking. `--check` only reports. `--yes` skips the question, and without a terminal the command refuses unless it is given. `kleya remote update` pushes the service of this `kleya`'s revision to a paired box and waits until the box has come back running it. Both verify what they install with BLAKE3. Details, limits and recovery are in [docs/remote-service.md](docs/remote-service.md#update-kleya-and-the-service-on-a-box).

## Agent skill (optional)

If you drive kleya from a coding agent (Claude Code, Cursor, OpenCode, Codex), you can install a companion **skill** that teaches the agent the launch / connect / templates / unattended-handoff workflows so it stops reaching for raw `aws ec2` commands.

```bash
curl --proto '=https' --tlsv1.2 -fsSL \
  https://github.com/antstanley/kleya/releases/download/v0.1.0-rc.7/install-skill.sh | sh
```

The installer autodetects which agents you have configured (it looks for `~/.claude/`, `~/.cursor/`, `~/.config/opencode/`, `~/.agents/`, `~/.codex/`) and writes the skill to each one's native location. Override with `--target=claude,opencode` (comma-separated) or `--target=all`, passed after `sh -s --`:

```bash
curl --proto '=https' --tlsv1.2 -fsSL \
  https://github.com/antstanley/kleya/releases/download/v0.1.0-rc.7/install-skill.sh | sh -s -- --target=claude,opencode
```

- `~/.claude/skills/using-kleya/SKILL.md` — Claude Code
- `~/.cursor/skills/using-kleya/SKILL.md` — Cursor (also picks up the Claude path)
- `~/.config/opencode/skills/using-kleya/SKILL.md` — OpenCode
- `~/.agents/skills/using-kleya/SKILL.md` — `.agents` folder spec (cross-agent fallback)
- `~/.codex/AGENTS.md` — Codex (appended between idempotent marker comments)

Restart your agent after install. The skill comes from the same release as the installer. `--version=<tag>` takes it from another release instead.

## Configuration

The TOML file is optional. Service launches also need [release and enrollment settings](docs/remote-service.md).

### File location

Resolved in this order:

1. `--config <path>` flag
2. `KLEYA_CONFIG` environment variable
3. `~/.config/kleya/config.toml` (or `.yaml`, `.json`, `.jsonc`)

### Format

TOML, YAML, JSON, and JSONC are all accepted. Format is detected from the extension.

### Example (`~/.config/kleya/config.toml`)

Field names marked _(AWS adapter)_ are interpreted by the AWS adapter; other adapters will accept their own equivalents.

```toml
default_region  = "eu-west-1"    # AWS region for the AWS adapter
default_profile = "default"      # delegate to SDK discovery

[defaults]
instance_type = "m8g.xlarge"
market        = "spot"           # or "on-demand"
spot_type     = "one-time"       # or "persistent"
ami_alias     = "amazon-linux-2023-arm64"   # AWS adapter — SSM-resolved at launch

[bootstrap]
# Optional path to a custom user-data script. If set, install_ghostty_terminfo
# has no effect (the script is passed through verbatim, base64-encoded).
# user_data_path = "~/.config/kleya/bootstrap.sh"
install_ghostty_terminfo = true

[ssh]
user         = "ec2-user"
tmux         = true
tmux_session = "kleya"
term         = "xterm-256color"  # TERM sent to the remote pty; "" sends local $TERM
extra_args   = []            # appended verbatim to the ssh argv

[keys]
dir              = "~/.config/kleya/keys"
default_key_name = "kleya-default"

# Optional per-template overrides. Templates are created on demand by
# `kleya template create`, or implicitly by `kleya launch --ssh --template <name>`.
[[templates]]
name           = "gpu"
instance_type  = "g6.xlarge"
# ami_id           = "ami-..."           # optional; otherwise resolved from ami_alias
# key_name         = "..."
# security_group_ids = ["sg-..."]
# subnet_id        = "subnet-..."

[[templates.tags]]
key   = "Project"
value = "gpu-experiments"
```

## Environment variables

| Variable | Effect |
|---|---|
| `KLEYA_CONFIG` | Path to config file (overrides default search) |
| `KLEYA_PROFILE` | Select an AWS profile unless --profile is supplied. |
| `KLEYA_PROVIDER` | Select the provider. Only `aws` is supported. |
| `KLEYA_REGION` | Provider region (overrides `default_region`). AWS adapter passes this to the SDK. |
| `KLEYA_LOG_FORMAT` | `text` (default) or `json` |
| `KLEYA_UPDATE_API_URL` | HTTPS endpoint with GitHub's releases API that `kleya update` and `kleya remote update` read instead of `api.github.com`, for a mirror. |
| `AWS_*` | Standard AWS SDK env vars (`AWS_ACCESS_KEY_ID`, `AWS_PROFILE`, …) — honoured by the SDK itself. |

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | User-data exceeds limits |
| 2 | Config invalid / pre-flight check failed, or `kleya update` without `--yes` and without a terminal |
| 3 | Instance, template, default VPC or subnet missing |
| 4 | Handle ambiguous (multiple instances match the name) |
| 5 | SSH not ready within timeout (default 180s) |
| 6 | Launch wait timed out (default 600s) |
| 7 | Key mismatch, orphan, permissions or unsupported algorithm |
| 8 | Cloud-init wait failed |
| 9 | Missing public DNS or unmanaged key fallback |
| 10 | Confirmation declined |
| 70 | Provider adapter error (SDK / network / API). On the AWS adapter this includes anything `aws-sdk-ec2` / `aws-sdk-ssm` surfaces. |
| 74 | I/O error |
| 130 | Cancelled (Ctrl-C / SIGINT) |

## Troubleshooting

Most adapter-specific failures surface as `Error::Adapter { provider, source }` (exit code 70) with the provider's own error in the `source` field. The list below is for AWS-adapter-specific cases that have a known kleya-side remediation.

**Missing default VPC (exit 3).** Automatic template creation requires the default VPC. Explicit template creation can use configured network fields.

**KeyMismatch.** The local and provider fingerprints disagree. Check the account, region and key name before changing either key. `--regenerate-key` applies only when the local key is absent.

**`SshNotReady` after 180s.** The probe couldn't reach port 22. Check the provider's firewall / security group allows your IP and that the instance actually started (`kleya list` or the provider console).

**`launch --ssh --connect` drops you mid-bootstrap.** Use `--wait-bootstrap` (the default when `--connect` is set unless `--no-wait-bootstrap` is also passed). The wait runs `cloud-init status --wait` over SSH before returning control.

## Design

The full design lives in [`.specs/`](.specs/) — product pages and shared guidelines indexed by [`.specs/README.md`](.specs/README.md). Start with [`.specs/00-overview.md`](.specs/00-overview.md). The pages most relevant to extending kleya:

- [`04-provider-port.md`](.specs/04-provider-port.md) — the `CloudCompute` trait, idempotency contract, and what a new adapter has to implement.
- [`06-launch-and-connect.md`](.specs/06-launch-and-connect.md) — launch orchestration, key lifecycle, SSH probe.
- [`11-credentials-and-sso.md`](.specs/11-credentials-and-sso.md) — credentials chain, profile / region resolution, and why kleya never owns login.

## License

Dual-licensed under `Apache-2.0 OR MIT` per [`Cargo.toml`](Cargo.toml#L13). You may use this crate under the terms of either, at your option.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for repo layout, tooling, conventions, and the release process. The canonical design spec at [`.specs/`](.specs/) is the source of truth for non-trivial changes.
