# 03 — Configuration

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya loads one optional provider-neutral configuration file. Serde fills omitted defaults. Command overrides apply separately during invocation.

---

## Responsibilities

1. Locate the config file via `--config` flag → `KLEYA_CONFIG` env → the canonical search list.
2. Parse the file by extension (`toml`, `yaml` / `yml`, `json`, `jsonc`) into the same `Config` struct.
3. Validate the parsed `Config` against `Config::validate`.
4. Report the chosen path with `config path`. `config show` serializes the loaded record including defaults, before command overrides.

The loader lives in `kleya-cli` ([config_loader.rs](../crates/kleya-cli/src/config_loader.rs)); the struct definitions and validator live in `kleya-core` ([config.rs](../crates/kleya-core/src/config.rs)).

---

## Precedence

Operator config remains local. Machine (`RemoteMachine`) and job (`RemoteJob`) files are separate, versioned UTF-8 JSON documents supplied explicitly. Per-Space configurations live under `~/.config/kleya/spaces/<space>.json` (overridable via `KLEYA_SPACES_DIR`, written atomically at mode `0600`).

Clap selects the explicit path from `--config` then `KLEYA_CONFIG`. Otherwise the loader takes the first existing file under `$HOME/.config/kleya/config` in extension order `toml`, `yaml`, `yml`, `json`, `jsonc`. A read or parse error stops selection. Serde supplies missing defaults and rejects unknown fields. No files are merged.

[ParsedConfig](../crates/kleya-core/src/parsed_config.rs) validates the record and retains a raw copy. Dispatch resolves the active compute provider plugin from `--provider`, then `KLEYA_PROVIDER`, then `Config.default_provider`, and forwards `--region` / `KLEYA_REGION` / `--profile` / `KLEYA_PROFILE` overrides to the selected `kleya-node-<provider>` plugin alongside its `[providers.<name>]` table. A command to a Node that is still pending with `secret` enrollment sends the same table and overrides to `kleyad`, for the provider in the binding, because `kleyad` then pairs the Node first.

If no file matches and neither `--config` nor `KLEYA_CONFIG` supplies a path, `Config::default()` is used directly and `Config::validate()` runs against the defaults (it always passes — the defaults are the canonical valid baseline).

`kleya config path` prints the resolved path or `<defaults; no file loaded>` when no file was used.

**`[spaces]`** says where the local stores of Spaces should be on this host. Only `kleya` reads it. It passes the directory for one Space to the daemon of that Space when it mounts it or moves its store, and the daemon [records](spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) where the store is. `kleya-spaced`, its worker and `kleyad` read no configuration file and work from that record alone. `kleya` never changes the configuration file.

With `--config` or `KLEYA_CONFIG`, two commands can see different settings. Each compares its own with the record, so at most one agrees with it while there is a store. The other stops and names the file that it has read. While there is no store, the command that mounts first decides.

---

## Canonical schema

TOML is the canonical form (`kleya config show` always emits TOML). YAML / JSON / JSONC deserialise into the same `Config` struct via serde — the per-format step is purely syntactic.

```toml
# Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
# Omit when using only bare-metal/macOS Nodes or Spaces without cloud compute.
default_provider = "aws"

# Optional Library that `kleya launch` attaches unless `--library` or `--no-library` is given.
default_library = "team"

[capabilities]
enabled = ["nodes", "spaces"]
auto_install = false
bin_dir = "~/.local/bin"

[spaces]
# Directory for the local stores of all Spaces. Each gets a directory of its own in it.
store_dir = "/Volumes/usb/kleya"

[spaces.docs]
# The same for the Space "docs" alone.
store_dir = "~/kleya-stores"

[credentials]
# Same SessionSources schema (preset -> { provider, selector, identity }),
# shared across built-in auth providers (`kleya-auth-aws`, `gh`, `gcloud`, `az`, `op`, keychains)
# and pluggable `kleya-auth-<name>` binaries in `capabilities.bin_dir`.
aws = { provider = "aws-sso", selector = "dev-readonly", identity = "111122223333/Developer" }
github = { provider = "gh", selector = "github.com", identity = "alice" }

[providers.aws]
# Opaque plugin-owned table forwarded verbatim to `kleya-node-aws` (`node-provider/v1`),
# validated strictly by the plugin itself.
region = "eu-west-1"
profile = "default"
account_id = "111122223333"  # optional; every command refuses another account
backend = "ec2"              # the only one
instance_type = "m8g.xlarge"
disk_gib = 100               # 8-16384
market = "spot"
spot_type = "one-time"
# ami_alias = "amazon-linux-2023-arm64"  # default: the image that fits instance_type
install_ghostty_terminfo = true
```

Top-level `kleya-core::config::Config` enforces `#[serde(deny_unknown_fields)]` on `default_provider`, `default_library`, `capabilities`, `spaces`, `credentials`, and `providers`, while keeping each `[providers.<name>]` entry an opaque map validated by `kleya-node-<name>` so adding Hetzner, GCP, or Docker compute providers never requires modifying `kleya-core`.

**Names in `[spaces]`.** The table has settings for all Spaces and one table for each Space that needs its own. The two cannot be confused: every setting directly in `[spaces]` has an underscore in its name, and the name of a Space cannot have one (`^[a-z0-9][a-z0-9-]{0,62}$`). A later setting follows the same rule. A key that is neither a known setting nor a valid name is refused, and so are an unknown field in the table of a Space and a duplicate key. A table for a Space that this host does not know is no error, because the Space can be created later. `[spaces.default]` is the table of a Space with that name and not a default for all.

---

## Built-in defaults

| Path | Default | Notes |
|---|---|---|
| `default_provider` | `None` | Optional default `kleya-node-<name>` plugin for `launch` / `list` / `terminate` |
| `default_library` | `None` | Optional Library for `kleya launch`. Existing Nodes and this machine are not changed by it |
| `capabilities.enabled` | `["nodes"]` | Default Tier 1 capabilities enabled on newly provisioned cloud Nodes; `spaces` activates on `kleya cap enable spaces` or `--space` |
| `capabilities.auto_install` | `false` | Require explicit `kleya cap enable <cap>` or `kleya node provider enable <p>` before downloading binaries |
| `capabilities.bin_dir` | directory of `current_exe` (fallback `~/.local/bin`) | Trusted search directory for `kleyad`, `kleya-<cap>d`, `kleya-node-<p>`, and `kleya-auth-<p>` binaries |
| `spaces.store_dir` | not set | Directory that has a directory for each Space, with its local store. Without it the store is in the [state directory](spaces/specs/06-ipc-and-daemon.md#daemon-lifecycle-and-unmounted-worker-mode) of the Space, `~/.config/kleya/spaces/<name>/` |
| `spaces.<name>.store_dir` | `spaces.store_dir` | The same for one Space. Its store is in `<store_dir>/<name>/`, too |
| `credentials` | `{}` | Optional `SessionSources` bindings shared across operator auth commands |
| `providers` | `{}` | Per-plugin configuration tables validated by each `kleya-node-<name>` plugin |

---

## Validation

`Config::validate()` runs after deserialization, regardless of source format:

- `default_provider`, when present, validates as a `PluginName` (`^[a-z][a-z0-9-]{0,31}$`).
- `default_library`, when present, validates as a `LibraryName` (`^[a-z][a-z0-9-]{0,31}$`, not `kleya-library`). Whether it exists is checked when a launch uses it.
- `capabilities.enabled` entries each validate as a `CapabilityName` (`^[a-z][a-z0-9-]{0,31}$`), and `capabilities.bin_dir` when set must be non-empty and NUL-free.
- `spaces.store_dir` and `spaces.<name>.store_dir` each begin with `/` or `~/` and have no control characters, so that every path in a message can be pasted into a shell. A relative path is refused, because `kleya` runs in many directories. Whether the directory exists is not looked at here, so a disk that is not connected fails no other command.
- `credentials` validates through [`sources.rs`](../crates/kleya-core/src/sources.rs) (rejecting duplicate keys, unknown fields, control characters, incompatible preset/provider pairs, and invalid identities).
- `providers` keys each validate as a `PluginName` without duplicate entries; per-provider settings inside `[providers.<name>]` are validated strictly by `kleya-node-<name>` at plugin invocation.

Validation failures return `ConfigInvalid` with status 2.

Two other limits apply at load time, before `validate()`:

- **File size**: `CONFIG_BYTES_MAX = 256 KiB`. Files above this cap are refused with `ConfigInvalid` rather than `Io`, so the exit code is the same as a malformed config.
- **UTF-8**: non-UTF-8 bytes surface as `ConfigInvalid { reason: "config not utf-8: ..." }`.

---

## Multi-format pipeline

```text
explicit --config <path> ──┐
KLEYA_CONFIG               ├── resolved_path() ── shellexpand("~") ── bounded read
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

---

## Shell expansion

The loader applies `shellexpand::tilde` to the selected config file path and expands a leading `~/` in `capabilities.bin_dir`, `spaces.store_dir` and `spaces.<name>.store_dir` using `HOME`. If `HOME` is not set, a `store_dir` with `~/` is refused when a command needs it. The raw record keeps original strings.

## Provider and credential consumers

The [schema](canonical-types.schema.json) describes `Config` and `CapabilitiesCfg`. Each `providers.<name>` table passes verbatim into `kleya-node-<name>` (`node-provider/v1`), and `credentials` passes into `kleya`'s session provider pipeline (see [`11-credentials-and-sso.md`](11-credentials-and-sso.md)).

## Assumptions and open questions

**Assumptions**

- `$HOME` is set. If `HOME` is unset *and* a path starts with `~/`, the expander falls back to the path verbatim; subsequent read then surfaces `Io(NotFound)`.
- One config file per invocation. Layering multiple files is not supported and is documented as out of scope.
- The four format parsers (`toml`, `serde-saphyr`, `serde_json`, `jsonc_parser`) agree on the same `serde` data model for the supported field set.

**Decisions**

- *`deny_unknown_fields` on top-level config structs with opaque `[providers.<name>]` maps.* **Catch top-level typos loudly while letting compute provider plugins own their own schemas.** Adding a new compute provider never requires modifying `kleya-core`.
- *Single `Config` struct shared across formats.* **One validator, one set of defaults, one schema.** Per-format quirks live in `parse_by_ext` only; everything downstream of that line is identical regardless of source.
- *Tilde expansion is `~/` only.* **No `~user` lookup, no `$VAR` substitution.** Covers the user's home directory without shell-environment dependencies.
- *Where the store should be, not where it is.* **`store_dir` is a wish, and a record in the state directory is the fact.** An edited or removed line cannot move a store. With both, Kleya notices the difference and says what to do, instead of beginning an empty store at the new place.
- *An underscore in every setting of `[spaces]`.* **Names of Spaces and of settings share one table.** This keeps the file short. A table of its own, such as `[spaces.by_name.<name>]`, would also be free of conflicts, but longer in every file for a conflict that the rule rules out.
- *`<dir>/<name>/` for one Space too.* **Both settings mean the same directory.** A line can go from one table to the other without a move, and two Spaces that name one directory do not collide.

**Open questions**

- (None at this stage.)
