# 03 — Configuration

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya loads one optional configuration file. Serde fills omitted defaults. Command overrides apply separately during invocation.

---

## Responsibilities

1. Locate the config file via `--config` flag → `KLEYA_CONFIG` env → the canonical search list.
2. Parse the file by extension (`toml`, `yaml` / `yml`, `json`, `jsonc`) into the same `Config` struct.
3. Validate the parsed `Config` against the cross-field rules in `Config::validate`.
4. Report the chosen path with `config path`. `config show` serializes the loaded record including defaults, before command overrides.

The file lives in `kleya-cli` ([config_loader.rs](../crates/kleya-cli/src/config_loader.rs)); the struct definitions and validator live in `kleya-core` ([config.rs](../crates/kleya-core/src/config.rs)).

---

## Precedence

For SSH attachments, resolve enabled presets after applying the existing opt-ins and opt-outs. A set `KLEYA_SESSION_PROVIDER` overrides every enabled preset using the existing absolute-path contract. An empty or relative override fails for active execution. Preview validates syntax and preset combinations but needs no provider binding, installed tool or authorization. Otherwise use the explicit per-preset binding, then its documented default only when the binding is absent. Validate source availability only for active presets during execution. Never retry a failed provider under a different source or identity. An attaching execution with no presets performs cleanup without selecting a source.

Operator config remains local. Machine and job files are separate, versioned UTF-8 JSON documents supplied explicitly. Resolve cwd and environment from service defaults, then the active machine revision, then job overrides. Merge environment by key. Job overrides affect only that execution. They never update the machine record, controller identity or adapter selection. The program itself runs with the development user's permissions.

Clap selects the explicit path from `--config` then `KLEYA_CONFIG`.
Otherwise the loader takes the first existing file under `$HOME/.config/kleya/config`
in extension order toml, yaml, yml, json, jsonc. A read or parse error stops selection.
Serde supplies missing defaults and rejects unknown fields. No files are merged.

[Config::parse](../crates/kleya-core/src/parsed_config.rs) validates the record and retains a raw copy.
Dispatch applies provider and region separately, with flags before KLEYA environment bindings before file defaults.
The AWS clients receive the resulting explicit region. The AWS profile order is `--profile`, `KLEYA_PROFILE`, nonblank `AWS_PROFILE`, then a non-default file profile. With no selection, the SDK resolves its own defaults. The file value `default` leaves SDK behavior intact. A blank selected file value is invalid. If AWS_PROFILE is present but empty or whitespace-only, skip it when considering the file. If that leaves no selection, explicitly pass the named default profile to the shared SDK loader. An unset AWS_PROFILE with no selection leaves the SDK override unset.

If no file matches and neither `--config` nor `KLEYA_CONFIG` supplies a path, `Config::default()` is used directly and `Config::validate()` runs against the defaults (it always passes — the defaults are the canonical "valid" baseline).

`kleya config path` prints the resolved path or `<defaults; no file loaded>` when no file was used.

---

## Canonical schema

The optional `[ssh.credential_sources]` table is a SessionSources map from preset names to SessionSource records. A binding alone never enables a preset. Each record names a provider, a non-secret selector and the expected public identity. Values are literal, with no shell or environment expansion. Unknown fields, blank or control-bearing strings, duplicate keys, incompatible preset/provider pairs and invalid identities are rejected. The same rules apply across TOML, YAML, JSON and JSONC. No secret, executable command or inline grant belongs in this table. See the [selector checks](../crates/kleya-core/src/sources.rs) and [setup guide](../README.md#choose-session-providers). `config show` round-trips these public settings without provider access.

```toml
[ssh.credential_sources]
aws = { provider = "credsd", selector = "dev-readonly", identity = "111122223333/Developer" }
github = { provider = "gh", selector = "github.com", identity = "alice" }
agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }
cloudflare = { provider = "windows-credential-manager", selector = "dev-dns", identity = "0123456789abcdef0123456789abcdef" }
```

The top-level SshCfg contains an optional source block `[ssh.credentials]`. Its populated SshCredentialsCfg has boolean fields git, github, agent, aws, gcp, azure and cloudflare plus delivery. Strict parsing rejects unknown fields. Template entries do not override session policy.

SshCfg accepts `[ssh.forward]` as SshForwardCfg with ordered port and path arrays. Each PortForward requires direction (local or remote), listen and connect. Each PathForward requires local and remote directory names. Its only mode is rsync-push. Each block rejects unknown fields. These are global SSH options.

TOML is the canonical form (`kleya config show` always emits TOML). YAML / JSON / JSONC deserialise into the same `Config` struct via serde — the per-format step is purely syntactic.

```toml
provider = "aws"
default_region  = "eu-west-1"
default_profile = "default"

[defaults]
instance_type = "m8g.xlarge"
market        = "spot"           # "spot" | "on-demand"
spot_type     = "one-time"       # "one-time" | "persistent"
ami_alias     = "amazon-linux-2023-arm64"

[bootstrap]
# user_data_path = "~/.config/kleya/bootstrap.sh"   # optional override
install_ghostty_terminfo = true
enable_credential_forwarding = false

[ssh]
user         = "ec2-user"
tmux         = true
tmux_session = "kleya"
term         = "xterm-256color"  # TERM sent to the remote pty; "" sends local $TERM
extra_args   = []                # appended verbatim to the ssh argv

[ssh.credentials]
delivery = "env-only"
git = false
github = false
agent = false
aws = false
gcp = false
azure = false
cloudflare = false

[ssh.forward]
port = []
path = []

[keys]
dir              = "~/.config/kleya/keys"
default_key_name = "kleya-default"

# SSH launches select templates with `kleya launch --ssh --template <name>`.
# A missing provider template is created only during a real SSH launch.
[[templates]]
name           = "gpu"
instance_type  = "g6.xlarge"
# ami_id           = "ami-..."           # optional for explicit template construction
# key_name         = "..."
# security_group_ids = ["sg-..."]
# subnet_id        = "subnet-..."

[[templates.tags]]
key   = "Project"
value = "gpu-experiments"
```

Every struct in `kleya_core::config` declares `#[serde(deny_unknown_fields)]` — typos or stale keys fail deserialization with a clear error rather than being silently dropped.

---

## Built-in defaults

SessionSources defaults to an empty map. Unbound `git` uses the single-key SSH agent and unbound `github` uses GitHub CLI for github.com when exactly one eligible identity exists. Each still requires explicit preset activation and confirmation. Other presets require a binding or the external override. No account is inferred from the provisioning profile.

All seven presets default to false. Delivery defaults to env-only. Persisting values requires an explicit env-file choice in configuration and consent for the selected destination. An empty block grants no access. For env-file, confirm persistent delivery separately for each destination and invocation. Refusal or unavailable interactive input aborts before preparation.

Both arrays default to empty. A path entry defaults to rsync-push. A TCP listener without a bind address resolves to 127.0.0.1 before argument assembly.

Serde fills omitted top-level fields from defaults. Individual template entries require a name. Each tag requires a key and value.

| Path | Default | Notes |
|---|---|---|
| `default_region` | `"eu-west-1"` | Matches the legacy `launch.sh` |
| `default_profile` | `"default"` | `default_profile` defaults to `"default"`. This file value delegates to the SDK. An explicit `--profile default` selects the named default profile. |
| `provider` | `"aws"` | Sole accepted Provider |
| `defaults.instance_type` | `"m8g.xlarge"` | Graviton4 — matches the legacy script |
| `defaults.market` | `"spot"` | |
| `defaults.spot_type` | `"one-time"` | |
| `defaults.ami_alias` | `"amazon-linux-2023-arm64"` | Resolved via SSM at launch time |
| `bootstrap.user_data_path` | `None` | Embedded `setup_devbox.sh.j2` is used |
| `bootstrap.install_ghostty_terminfo` | `true` | Both embedded render paths use this switch. Opaque scripts bypass rendering. |
| `bootstrap.enable_credential_forwarding` | `false` | Enables the embedded session helper and SSH environment support. |
| `ssh.user` | `"ec2-user"` | AL2023 |
| `ssh.tmux` | `true` | `tmux new-session -A -s <session>` appended to argv |
| `ssh.tmux_session` | `"kleya"` | ConnectService checks CLI overrides and configured session names used with credential presets |
| `ssh.term` | `"xterm-256color"` | Sent via `ssh -o SetEnv TERM=…`; avoids "missing or unsuitable terminal" when the local `$TERM` (e.g. `xterm-ghostty`) has no terminfo on the remote. `""` forwards the local `$TERM` unchanged |
| `ssh.extra_args` | `[]` | |
| `keys.dir` | `"~/.config/kleya/keys"` | Created at mode `0o700`; pem files at `0o600` |
| `keys.default_key_name` | `"kleya-default"` | Fallback for a managed instance lacking a `kleya:key` tag |
| `templates` | `[]` | Zero templates is valid — the zero-config `default` template is created on demand |

Automatic template creation, default key fallback, SSH environment support and session provider defaults apply to SSH only. Service launch uses the global compute defaults and Ghostty switch. Automatic template creation resolves a subnet by zone then ID and selects the kleya-default group. Only the group reaches the AWS template request. See [launch](06-launch-and-connect.md).

---

## Validation

`Config::validate()` runs after deserialization, regardless of source format. Parsing also checks provider, template names, AMI, subnet and security group identifiers.

- `Region::new(&self.default_region)` — must match `^[a-z]{2}-[a-z]+-[0-9]+$`.
- `KeyName::new(&self.keys.default_key_name)` — must match the `KeyName` regex (see [01-domain-model.md](01-domain-model.md)).
- `self.templates.len() <= TEMPLATES_COUNT_MAX (64)`.
- For each template:
  - `key_name`, if set, parses as a `KeyName`.
  - `tags.len() <= TAGS_PER_TEMPLATE_MAX (50)`.
  - Each `(key, value)` parses via `Tag::new` — non-empty key, byte caps from `TAG_KEY_BYTES_MAX` / `TAG_VALUE_BYTES_MAX`.
- `defaults.market` is `"spot" | "on-demand"`.
- `defaults.spot_type` is `"one-time" | "persistent"`.

Validation failures return ConfigInvalid with status 2. Nested errors can identify a rule without naming the full field path or template index.

Forwarding entries deserialize as strings. Attachment checks endpoint grammar, nonempty directories, duplicates and raw-option conflicts after combining config and flags. A selected preset also requires empty `ssh.extra_args`, a nonempty ASCII login containing only letters, digits, underscores, dots or hyphens with no leading hyphen, and a terminal value without whitespace. See [attachment](06-launch-and-connect.md#argv-assembly).

Two other limits apply at load time, before `validate()`:

- **File size**: `CONFIG_BYTES_MAX = 256 KiB`. Files above this cap are refused with `ConfigInvalid` rather than `Io`, so the exit code is the same as a malformed config.
- **UTF-8**: non-UTF-8 bytes surface as `ConfigInvalid { reason: "config not utf-8: ..." }`.

---

## Multi-format pipeline

```
explicit --config <path> ──┐
KLEYA_CONFIG               ├── resolved_path() ── shellexpand("~") ── fs::read
search ~/.config/kleya/    ┘                                              │
                                                                          ▼
                                                       parse_by_ext(path, text)
                                                                          │
                                                                          ▼
                                                                       Config
                                                                          │
                                                                          ▼
                                                            Config::validate() ── Ok / Err
```

`parse_by_ext` chooses on the lowercased extension:

| Extension | Parser |
|---|---|
| `.toml` | `toml::from_str` |
| `.yaml`, `.yml` | `serde_saphyr::from_str` |
| `.json` | `serde_json::from_str` |
| `.jsonc` | `jsonc_parser::parse_to_serde_value::<Option<Config>>` preserves duplicate-key checks |

Anything else returns `ConfigInvalid { reason: "unknown config extension: <ext>" }`. Deserialization failures use `ConfigInvalid` with a `parse:` prefix. JSONC syntax errors use `jsonc:` and a missing JSONC value gives `jsonc empty`.

The [round-trip tests](../crates/kleya-cli/tests/config_roundtrip.rs) compare defaults across TOML, YAML and JSON and parse a separate commented JSONC fixture.

---

## Shell expansion

The loader applies `shellexpand::tilde` to the selected path. ParsedConfig expands a leading `~/` in key directory and bootstrap paths using HOME. The raw record keeps original strings.

## Template consumers

The [schema](canonical-types.schema.json) describes populated Config records. Empty forwarding strings can reach this record before attachment validation.
Defaults carries compute choices, BootstrapCfg supplies launch rendering options, SshCfg controls attachment and KeysCfg holds local storage settings. Each TemplateCfg contains optional overrides and TagCfg key/value pairs.

ParsedConfig::template returns the first matching name in file order. Duplicate names are accepted.

Explicit template create and update take CLI key, type and AMI before corresponding template values.
Key and type fall back to global defaults. AMI can remain absent.
These commands copy configured network fields and tags into TemplateSpec and use `--user-data` or an embedded render with the configured Ghostty setting.
Automatic creation during launch uses the named entry's tags, global compute and bootstrap defaults,
the resolved AMI and the default network. The [EC2 builder](04-provider-port.md#aws-adapter--awsec2) omits subnet_id on both paths. Existing provider templates bypass that creation path.

## Assumptions and open questions

**Assumptions**

- `$HOME` is set. If `HOME` is unset *and* a path starts with `~/`, the expander falls back to the path verbatim; subsequent `fs::read` then surfaces `Io(NotFound)`.
- One config file per invocation. Layering multiple files is not supported and is documented as out of scope.
- The four format parsers (`toml`, `serde-saphyr`, `serde_json`, `jsonc_parser`) agree on the same `serde` data model for the supported field set. The [fixtures](08-testing.md#cli-fixtures) sample this property. They do not exercise every valid configuration.

**Decisions**

- *`deny_unknown_fields` on every config struct.* **Typos must fail loud.** Silently accepting stale or misspelled keys is the most common configuration footgun; the cost of an error message naming the unknown field is small.
- *Single `Config` struct shared across formats.* **One validator, one set of defaults, one schema.** Per-format quirks live in `parse_by_ext` only; everything downstream of that line is identical regardless of source.
- *Size bound.* **Checked the buffer before parsing.** The loader reads the file into memory before checking its length.
- *Tilde expansion is `~/` only.* **No `~user` lookup, no `$VAR` substitution.** Either feature would need a `pwd` / shell-environment dependency; the limited form covers the user's home directory which is the only documented use case.

**Open questions**

- Should the config loader bound the read itself as well as the parser input?
