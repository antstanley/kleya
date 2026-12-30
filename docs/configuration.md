# Configuration Reference

You need no configuration file to begin. Write one to set defaults, such as your region in AWS or the size of a Node. Each Space also has [a file of its own](#per-space-configuration-configkleyaspacesnamejson), which `kleya space init` makes, and some settings can come from [environment variables](#environment-variables).

**Keep a copy of `~/.config/kleya/spaces/<name>.key`** of each Space that you made. Nobody can open the Space as its owner without this file. The other files can be made again.

## Configuration file search order

`kleya` uses the first of these that exists, and only that one:

1. `--config <path>` CLI flag
2. `KLEYA_CONFIG` environment variable
3. First existing file under `$HOME/.config/kleya/` in extension order:
   - `~/.config/kleya/config.toml`
   - `~/.config/kleya/config.yaml`
   - `~/.config/kleya/config.yml`
   - `~/.config/kleya/config.json`
   - `~/.config/kleya/config.jsonc`
4. The defaults, if there is no file.

The end of the file name decides the format. Kleya refuses a file that is larger than **256 KiB**, is not UTF-8, names a key twice or has a field that it does not know. The exit code is then `2`.

See which file counts, and what is in it:

```bash
kleya config path   # the file, or "<defaults; no file loaded>"
kleya config show   # all settings with their defaults, without the options of a command
```

## Full annotated `config.toml`

Every line is optional. The lines that begin with `#` are examples that you may not need. A table `[providers.<name>]` belongs to the plugin for that provider, which checks it.

```toml
# The provider for `kleya launch`, `list` and `terminate`. "aws" comes with Kleya.
# Leave it out if you use only Spaces, or only machines of your own.
default_provider = "aws"

# Optional Library that `kleya launch` attaches unless you give --library or --no-library.
# A directory in ~/.config/kleya/libraries/. Default: none. Existing Nodes and this machine are not changed.
# default_library = "team"

[capabilities]
# What a Node gets when you launch it, and what `kleya cap update` updates on this machine.
# Default: ["nodes"]. With "spaces", a Node can open a Space later. `kleya launch --space` adds it too.
enabled = ["nodes", "spaces"]

# The directory with the other programs of Kleya, such as `kleyad` and `kleya-node-aws`.
# Default: the one that `kleya` is in, or else ~/.local/bin.
# bin_dir = "~/.local/bin"

# An existing directory on another disk for the local stores of all Spaces on this machine.
# Each gets a directory of its own there. Default: ~/.config/kleya/spaces.
# Changing it does not move a store that exists.
# [spaces]
# store_dir = "/Volumes/usb/kleya"

# The same for the Space "docs" alone.
# [spaces.docs]
# store_dir = "~/kleya-stores"

[credentials]
# Where the logins for programs come from. Never write a secret here: `kleya config show` prints it.
# See https://github.com/antstanley/kleya/blob/main/docs/credentials.md
# aws = { provider = "aws-sso", selector = "dev-readonly", identity = "111122223333/Developer" }
# github = { provider = "gh", selector = "github.com", identity = "alice" }
# gcp = { provider = "gcloud", selector = "alice@example.com", identity = "alice@example.com" }
# agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }

[providers.aws]
region = "eu-west-1"                  # default: "eu-west-1"
# profile = "sandbox"                 # optional AWS CLI profile; default: SDK default chain
# account_id = "111122223333"         # optional; every command refuses another account
# endpoint_url = "http://localhost:4566" # optional custom endpoint (e.g. Floci emulator)
backend = "ec2"                       # how a Node runs; "ec2" is the only one
instance_type = "m8g.xlarge"          # default: "m8g.xlarge"
disk_gib = 100                        # root disk in GiB, 8-16384; default: 100
market = "spot"                       # "spot" (default) or "on-demand"
spot_type = "one-time"                # "one-time" (default) or "persistent"; not with market = "on-demand"
# ami_alias = "amazon-linux-2023-arm64" # or "amazon-linux-2023-x86_64"; default: the one that fits the instance type
# ami_id = "ami-0123456789abcdef0"    # optional explicit AMI ID overriding ami_alias
# subnet_id = "subnet-0123456789abcd" # optional subnet overriding default VPC lookup
# Only for a KMS key and instance profile that `kleya node provider setup aws` did not make.
# Set both or neither.
# enrollment_key_arn = "arn:aws:kms:eu-west-1:111122223333:key/<key-id>"
# instance_profile_arn = "arn:aws:iam::111122223333:instance-profile/<name>"
install_ghostty_terminfo = true       # default: true
install_dev_tools = false             # install AL2023 "Development Tools" group; default: false
node_major = 24                       # Node.js major version (>= 18), installed with mise; default: 24
python_version = "3.12"               # Python version installed in bootstrap; default: "3.12"

# Only for a `kleya` that you built yourself. A release finds its Linux binaries without this.
# See https://github.com/antstanley/kleya/blob/main/docs/nodes.md#binaries-on-first-boot
# [providers.aws.artifacts.arm64]     # or .x86_64
# kleyad = { url = "https://<your-host>/kleyad", sha256 = "<64-hex>" }
# kleya-noded = { url = "https://<your-host>/kleya-noded", sha256 = "<64-hex>" }
# kleya = { url = "https://<your-host>/kleya", sha256 = "<64-hex>" }
# kleya-enroll-aws = { ... }          # for `--enrollment secret`
# kleya-spaced = { ... }              # if "spaces" is enabled
```

`auto_install` under `[capabilities]` is accepted and has no effect: Kleya installs a program only when you run `enable` or `update`, or name it in the installer.

### Runtime override precedence

- **Compute provider:** `--provider <name>` → `KLEYA_PROVIDER` → `default_provider` in config.
- **Region & profile:** `--region` or `KLEYA_REGION`, and `--profile` or `KLEYA_PROFILE`, count more than `region` and `profile` in `[providers.<name>]`. They also count for a command such as `kleya node exec` that has to pair a launched Node first.
- **AWS custom endpoint:** `providers.aws.endpoint_url` takes precedence over `KLEYA_AWS_ENDPOINT_URL`.

## Per-Space configuration (`~/.config/kleya/spaces/<name>.json`)

`kleya space init` makes this file, which only your user can read. Edit it to change a setting, and then mount or attach the Space again. Its `space_name` must be `<name>`: commands refuse a copy of the file under another name.

```json
{
  "space_name": "work",
  "space_id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "bucket": "my-kleya-spaces",
  "prefix": "",
  "endpoint_url": null,
  "region": "eu-west-1",
  "key_store": "file",
  "key_selector": null,
  "cache_max_gib": 20,
  "commit_signing": true,
  "credential_sources": {},
  "author_template": {
    "author_name": "Alice Example",
    "author_email": "alice@example.com"
  }
}
```

| Field | Default / Constraints | Description |
|---|---|---|
| `space_name` | `^[a-z0-9][a-z0-9-]{0,62}$` (`1..=63` bytes) | Name of the Space on this machine |
| `space_id` | Derived from root key | ID of the Space, the same on every machine |
| `bucket` | Required, non-empty | S3-compatible bucket name |
| `prefix` | `""` | Optional key prefix within the bucket |
| `endpoint_url` | `null` | Custom S3 endpoint URL (R2, Tigris, MinIO) |
| `region` | `null` | S3 region name |
| `key_store` | `"file"` | Where the root key is: `"file"`, `"macos-keychain"`, or `"op"` for 1Password, [with a step by hand](spaces.md#initialize-kleya-space-init). `"windows-credential-manager"` does not work yet |
| `key_selector` | `null` | Only for `"op"`: what `op read` needs to find the key |
| `cache_max_gib` | `20` (`1..=16384`) | How much file content this machine keeps, in GiB. See [Chunk cache and disk space](spaces.md#chunk-cache-and-disk-space) |
| `commit_signing` | `true` | [Sign commits](spaces.md#unattended-hybrid-commit-signing--verify-commit) that are made in `kleya space exec` |
| `credential_sources` | Copied from `[credentials]` on `init` | Sources of logins for this Space alone. They count more than `[credentials]`, for `kleya space creds sync` and for `--preset` together with `--space` |
| `author_template` | From the options of `space init` or your Git settings | Optional `{ author_name, author_email }` for [commits](spaces.md#author-of-commits). `{workspace}` in them becomes the name of the workspace |
| `hydration` | Unset | Optional [rules for the sources](#hydration-rules) that file contents are read from |
| `host_files` | Unset | `{ "disabled": ["pnpm", "uv", "cargo"] }` names the tools that keep their packages or build files in the mount, and not [on the disk of the host](spaces.md#packages-and-build-files-outside-the-mount). Mount or attach the Space again after a change |

With `"key_store": "file"`, the root key is in `~/.config/kleya/spaces/<name>.key`. `kleya space init` never replaces the configuration or the key. It accepts an existing file only to finish a Space whose `init` was interrupted, and only if the options agree with the file.

### Hydration rules

`hydration` changes from where a host reads file contents that it does not have. Without it, every host [measures its sources](spaces.md#where-file-contents-come-from) and uses the best one.

```json
"hydration": {
  "local_site": "home",
  "rules": [
    { "reader": "aws-eu-west-1", "source": "s3", "strategy": "prefer", "max_concurrency": 32 },
    { "reader": "aws-eu-west-1", "source": "home", "strategy": "fallback" },
    { "reader": "home", "source": "home", "strategy": "prefer" }
  ]
}
```

| Field | Default / Constraints | Description |
|---|---|---|
| `local_site` | Unset; `^[a-z0-9][a-z0-9-]{0,62}$`, not `s3` | Site of this machine, for `kleya space mount` without `--site` |
| `rules` | `[]`, at most 64 | The first rule whose `reader` and `source` both match applies. Without one, a source is `adaptive` |
| `rules[].reader` | Required | Host that reads: a site, a 64-hex endpoint ID, or `*` for all |
| `rules[].source` | Required | Host it reads from: the same, or `s3`. `*` also covers `s3` |
| `rules[].strategy` | Required | See below |
| `rules[].max_concurrency` | `16` (`1..=64`); not with `never` | Chunks requested from one such source at a time |

| Strategy | Meaning |
|---|---|
| `prefer` | Asked before all `adaptive` sources |
| `adaptive` | Ranked by what was measured |
| `fallback` | Asked only if every other source fails or does not have the chunk |
| `never` | Not read from. A read fails if only such a source has the chunk. With `s3` as the source, files that you change stay on the disk after they are stored, because they could not be fetched again. The rule does not end anyone's access |

New rules take effect on a host the next time you mount or attach the Space there.

## Local files and directories

| Path | Mode | Owner | Purpose |
|---|---|---|---|
| `~/.config/kleya/config.{toml,yaml,yml,json,jsonc}` | — | `kleya` | Operator configuration file |
| `~/.config/kleya/daemon/` | `0700` | `kleyad` (workstation) | Durable `identity`, `pqc_identity`, `lock`, and `bindings/`, the paired and revoked Nodes |
| `/var/lib/kleya/` | `0700` | `kleyad --system-node` | Remote Node `identity`, `pqc_identity`, `lock`, `binding.json` |
| `~/.config/kleya/bindings/` | `0700` | `kleya` | Paired and revoked `<host_id>.json` (`0600`) records, `aliases.json`, and `lock` |
| `~/.config/kleya/spaces/` | `0700` | `kleya` / `kleya-spaced` | `<space>.json`, `<space>.key` (`0600`), and default local Space state. `<space>/store/` is the encrypted [local store](spaces.md#what-stays-on-a-host), which can have edits that are stored nowhere else. `kleya space unmount <space> --discard` deletes it. With [`store_dir`](spaces.md#put-the-local-store-on-another-disk), only `store/` is elsewhere, and `<space>/store-location.json` records where |
| `<store_dir>/<space>/` | `0700` | `kleya-spaced` | The local store of a Space whose place you have chosen, and `place.json`, by which Kleya recognizes the disk |
| `/var/lib/kleya/spaces/` | `0700` | `kleya-spaced --system-node` | Local Space state on a Node |
| `~/.config/kleya/session/` | `0700` | `kleya` | Dedicated session issuer pins (`<preset>.pub`, `<preset>.sig`) and WSL bridge files |
| `~/.config/kleya/creds/` | `0700` | `kleya` | [Stored secrets](credentials.md#stored-secrets) in `secrets/<name>.json` (`0600`), on Linux with the value, and `deliveries.jsonl`, the list of the Nodes that got one. Do not copy `secrets/` or put it in a repository |
| `~/.config/kleya/run/` (or `$XDG_RUNTIME_DIR/kleya`, `/run/kleya`, or `/tmp/kleya-<uid>`) | `0700` | `kleyad` | `kleyad.sock`, `kleyad-streams.sock`, and `caps/<cap>/<instance>.sock` (`0600`) |
| `~/.cache/kleya/workspaces/` (or below `$XDG_CACHE_HOME`) | `0700` | `kleya-spaced` | [Packages of pnpm and uv, and build files of Cargo](spaces.md#packages-and-build-files-outside-the-mount) in `kleya space exec`, for each Space and workspace. Not encrypted, and deleted at the unmount |
| `~/space/<name>` | — | `kleya space mount` | Default local Space mountpoint |

## Environment variables

### `kleya` CLI

| Variable | CLI flag | Default | Effect |
|---|---|---|---|
| `KLEYA_CONFIG` | `--config` | Search order above | Explicit config file path |
| `KLEYA_PROVIDER` | `--provider` | `default_provider` | Compute provider plugin name (e.g. `aws`) |
| `KLEYA_PROFILE` | `--profile` | Unset | Pass-through provider profile forwarded to `kleya-node-<provider>` |
| `KLEYA_REGION` | `--region` | Unset | Pass-through provider region forwarded to `kleya-node-<provider>` |
| `KLEYA_LOG_FORMAT` | `--log-format` | `text` | Diagnostic log formatter on stderr: `text` or `json` |
| `KLEYA_EXPECTED_ACCOUNT` | `--expected-account` *(hidden)* | Unset | Pins verified provider scope across local terminal adapter child spawns |
| `KLEYA_SPACE` | `space sign-commit --space` | Set by `kleya space exec` | Space for which Git signs a commit |
| `KLEYA_SPACE_WS` | `space sign-commit --ws` | Set by `kleya space exec` | Workspace for which Git signs a commit |
| `KLEYA_HOST_DIR` | `space exec --no-host-files` | Set by `kleya space exec` | Directory [outside the mount](spaces.md#packages-and-build-files-outside-the-mount) for packages and build files of the workspace. A project can use it for other files that can be made again. `KLEYA_HOST_VARIABLES` beside it is for `kleya` itself |
| `KLEYA_RUNTIME_DIR` | — | Auto-resolved | Override `kleyad` Unix socket runtime directory, also for the daemons that `kleya` starts. `kleya-noded` sets it for the programs that it starts. With `/run/kleya`, `kleya` also looks for the local stores of Spaces where the daemons of a Node keep them (`/var/lib/kleya/spaces`) |
| `KLEYA_BINDINGS_DIR` | — | `~/.config/kleya/bindings` | Override local `HostBinding` trust store directory |
| `KLEYA_SPACES_DIR` | — | `~/.config/kleya/spaces` | Override per-Space config and key envelope directory |
| `KLEYA_PEER_DIRECT_ADDRS` | — | Unset | Comma-separated `host:port` direct address hints passed to `kleyad` when dialing peers (useful on LAN/loopback) |
| `KLEYA_NO_COMPRESSION` | — | Unset | Set to `1` to disable zstd compression on pipe-mode `node exec` / `harness` and `node copy` |
| `KLEYA_ALLOW_REVISION_MISMATCH` | — | Unset | Set to `1` to allow `kleya`, `kleyad`, and `kleya-noded` to connect across differing build revisions (for development only). The local `kleyad` reads it when it starts, so run `kleya daemon stop` after changing it. `kleya node update` does not need it |
| `KLEYA_UPDATE_API_URL` | — | `https://api.github.com` | HTTPS mirror endpoint implementing GitHub's Releases API for `kleya update`, `cap enable/update`, `node provider enable/update`, and the digests that `kleya launch` looks up. A Node itself always downloads from `https://dl.kleya.dev` |
| `KLEYA_SESSION_PROVIDER` | — | Unset | Absolute path to an external session credential provider executable overriding all `[credentials]` bindings and `kleya-auth-*` plugins |
| `RUST_LOG` | — | `kleya=info,warn` | Standard `tracing-subscriber` filter override (also honored by `kleyad`, `kleya-noded`, `kleya-spaced`, and `kleya-node-aws`) |

### `kleya-node-aws` compute provider plugin

| Variable | Required? | Effect |
|---|---|---|
| `KLEYA_AWS_ENDPOINT_URL` | Optional | Fallback custom AWS endpoint URL when `providers.aws.endpoint_url` is unset |
| `AWS_*` | Standard SDK | Honored by `kleya-node-aws` and `kleya-spaced` (`space-s3`), e.g. `AWS_PROFILE`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` |

### System & session helper variables

| Variable | Consumer | Effect |
|---|---|---|
| `HOME` | All binaries | Base directory for config, daemon state, bindings, Spaces, and default mountpoints |
| `XDG_RUNTIME_DIR` | `kleya`, `kleyad`, `kleya-noded`, `kleya-spaced` | Preferred base for `<run_dir>` (`$XDG_RUNTIME_DIR/kleya`) when absolute, non-symlink, owned by you, and mode `0700` |
| `XDG_STATE_HOME` | `kleya` | No longer moves the local stores of Spaces; [`store_dir`](spaces.md#put-the-local-store-on-another-disk) does. If an earlier version has left something in `$XDG_STATE_HOME/kleya/spaces`, `kleya` says how to use it |
| `XDG_CACHE_HOME` | `kleya-spaced` | Base for the [packages and build files outside the mount](spaces.md#packages-and-build-files-outside-the-mount), if absolute. Otherwise `~/.cache` |
| `XDG_CONFIG_HOME` | `kleya` (`gh` adapter) | Fallback location for GitHub CLI `hosts.yml` (`$XDG_CONFIG_HOME/gh/hosts.yml`) |
| `GH_CONFIG_DIR` | `kleya` (`gh` adapter) | Explicit GitHub CLI config directory |
| `SSH_AUTH_SOCK` | `kleya` (`ssh-agent` adapter) | SSH agent socket for `git` session preset |
| `OP_SESSION`, `OP_SESSION_<account-id>` | `kleya` (`op` adapter) | Forwarded exclusively to `op` subprocesses for manual 1Password CLI sessions |
| `CLOUDSDK_CONFIG`, `AZURE_CONFIG_DIR` | `kleya` (`gcloud` / `az` adapters) | Forwarded to `gcloud` and `az` subprocesses |
| `WSL_INTEROP`, `WSL_DISTRO_NAME` | `kleya` (`windows-credential-manager` adapter) | Forwarded to the signed WSL PowerShell bridge |
| `DBUS_SESSION_BUS_ADDRESS` | `kleyad`, `kleya` | Passed to `systemctl --user` supervision and Linux keyring helpers |
| `TERM` | `kleya connect`, `node harness --pty` | Forwarded as the remote PTY `TERM` value |
| `USER` | `kleya-noded` | Default username in remote process environments (fallback `ec2-user`) |

### What the daemons get

`kleya` starts `kleyad` and `kleya-spaced` for you, and they go on running after your shell is closed. So they do not get a secret that you happen to have in a variable, such as `NPM_TOKEN` or `GH_TOKEN`. They get only these variables:

| Variables | What for |
|---|---|
| `HOME`, `USER`, `LOGNAME`, `TMPDIR`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`, `XDG_STATE_HOME` | Your files, settings and logins |
| `PATH` | To find `git` and `jj`. Directories of a project, and those that other users can write to, [are left out](troubleshooting.md#git-is-not-used-or-git-is-not-installed) |
| `DBUS_SESSION_BUS_ADDRESS` | Services and key stores on Linux |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, also in lower case, `SSL_CERT_FILE`, `SSL_CERT_DIR` | The network. If the URL of your proxy has a password, the daemons keep it |
| `LANG`, and all that begin with `LC_` | Your language |
| `RUST_LOG`, `MALLOC_ARENA_MAX`, `KLEYA_ALLOW_REVISION_MISMATCH`, `KLEYA_AWS_ENDPOINT_URL` | Settings of the daemons |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_CONTAINER_AUTHORIZATION_TOKEN`, `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, `AWS_WEB_IDENTITY_TOKEN_FILE` | Your login at AWS, for the bucket of a Space |
| All others that begin with `AWS_`, such as `AWS_PROFILE`, unless the name has `KEY`, `PASSPHRASE`, `PASSWORD`, `SECRET` or `TOKEN` in it | Settings for AWS |
| `AWS_VAULT_KEYCHAIN_NAME` | For `aws-vault` |

- **To change one**, end the daemon and start it again: `kleya daemon stop` for `kleyad`, and `kleya space unmount <SPACE>` and `kleya space mount <SPACE>` for a Space.
- **After an update to this version**, do the same once. A daemon that an earlier version started keeps all variables that it got.
- **Does your AWS profile have a `credential_process`?** The program gets only the variables above, and is not found in a directory of a project. If it needs another one, [give it the value in another way](troubleshooting.md#nothing-complete-from-its-bucket-since-).
- **On a Node**, the system starts the daemons, and they get nothing from your shell.
