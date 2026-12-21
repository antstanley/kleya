# 05 — Bootstrap Rendering

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya` bootstraps each instance with a single user-data shell script that the EC2 instance executes via cloud-init on first boot. The script and the `ghostty.terminfo` source it installs are embedded in the binary via `include_str!` at compile time — no network fetch at runtime. Rendering and encoding are pure functions in `kleya-core::bootstrap`; they have no I/O dependencies.

---

## Responsibilities

1. Embed the `setup_devbox.sh.j2` minijinja template and the `ghostty.terminfo` source as compile-time constants.
2. Render the template into a complete shell script via `bootstrap::render::render(vars)`.
3. Encode the script for the EC2 `user-data` wire format (gzip + base64 by default; base64-only when the operator supplies an override script).
4. Enforce the EC2 16 KiB user-data limit at the right boundary so an oversized script returns `Error::UserDataTooLarge` before submitting the template.

The assets live in [crates/kleya-bootstrap-assets/](../crates/kleya-bootstrap-assets/); the rendering and encoding functions live in [crates/kleya-core/src/bootstrap/](../crates/kleya-core/src/bootstrap/).

---

## Embedded assets

```rust
// crates/kleya-bootstrap-assets/src/lib.rs
pub const SETUP_TEMPLATE: &str   = include_str!("../assets/setup_devbox.sh.j2");
pub const GHOSTTY_TERMINFO: &str = include_str!("../assets/ghostty.terminfo");
pub const SESSION_HELPER: &str   = include_str!("../assets/session.py");
pub const SERVICE_GUARD: &str    = include_str!("../assets/service.sh");
pub const SERVICE_INSTALL: &str  = include_str!("../assets/install_service.sh");
```

A non-empty assertion test guards the setup and terminfo constants. The SSH renderer supplies [session.py](../crates/kleya-bootstrap-assets/assets/session.py) as `session_helper`, and the service renderer composes [service.sh](../crates/kleya-bootstrap-assets/assets/service.sh) and [install_service.sh](../crates/kleya-bootstrap-assets/assets/install_service.sh) around the base template. The `ghostty.terminfo` file carries a header comment with the source commit SHA from `ghostty-org/ghostty`; bumping it is an ordinary commit.

---

## Template variables

BootstrapVars includes the boolean enable_credential_forwarding, false by default. New embedded templates enable support only when configured during creation. No credential value enters rendered user-data.

[crates/kleya-core/src/bootstrap/render.rs](../crates/kleya-core/src/bootstrap/render.rs).

```rust
pub struct BootstrapVars<'a> {
    pub install_ghostty_terminfo: bool,
    pub enable_credential_forwarding: bool,
    pub ghostty_terminfo_source: &'a str,
    pub install_dev_tools: bool,
    pub node_major: u8,
    pub python_version: &'a str,
    pub extra_pre_lines: &'a [String],
    pub extra_post_lines: &'a [String],
}
```

The default constructor `BootstrapVars::default_with(GHOSTTY_TERMINFO)` sets:

| Field | Default |
|---|---|
| `enable_credential_forwarding` | `false` |
| `install_ghostty_terminfo` | `true` |
| `ghostty_terminfo_source` | `kleya_bootstrap_assets::GHOSTTY_TERMINFO` |
| `install_dev_tools` | `false` |
| `node_major` | `24` |
| `python_version` | `"3.12"` |
| `extra_pre_lines` / `extra_post_lines` | empty slices |

`render(vars)` calls `render_with(SETUP_TEMPLATE, vars)`; tests use the same `render_with` against inline test templates for fine-grained assertions. An empty template, Node major below 18, MiniJinja failure or empty result returns `Error::BootstrapRender`.

The service renderer ([bootstrap/service.rs](../crates/kleya-core/src/bootstrap/service.rs)) takes the existing `BootstrapVars` with forwarding forced off, plus separate public arguments (`ServiceConfig` and `ServiceBinary`) for the controller, nonce, enrollment mode, delivery key ARN, and pinned Linux release URL and SHA-256 digest (`KLEYA_SERVICE_AARCH64_URL` / `KLEYA_SERVICE_AARCH64_SHA256` for `amazon-linux-2023-arm64`, or `KLEYA_SERVICE_X86_64_URL` / `KLEYA_SERVICE_X86_64_SHA256` for `amazon-linux-2023-x86_64`). The `BootstrapVars` shape stays unchanged.

---

## Template body

With forwarding support enabled, the script installs `/usr/local/bin/kleya-session`, adds `AcceptEnv KLEYA_SESSION`, checks sshd configuration and reloads sshd. Existing templates and opaque overrides receive no automatic modification. A requested mode without matching support fails before credential access and reports the missing capability. No silent switch to persistent delivery occurs.

Cloud-init installs system support as root and runs the developer tool installers under `sudo -H -u ec2-user` with the Amazon Linux login home. The embedded bootstrap installs rsync. Existing boxes and operator-supplied scripts receive no retroactive installation. SSH directory sync requires rsync on both ends. Pure network forwarding does not require rsync. Service payloads travel over iroh.

The service install step creates `/opt/kleya/bin` owned by `ec2-user`, installs the verified executable there with that owner, links `/usr/local/bin/kleya` to it, writes `/usr/local/libexec/kleya-restore` and adds it to the unit as an `ExecStartPre` step after the SSH check. `ExecStart` is `/opt/kleya/bin/kleya service`. It also writes `/usr/local/libexec/kleya-unconfirmed` and adds it to the unit as an `ExecStopPost` step. Neither step runs as root. **Ownership.** The executable and its directory are writable by `ec2-user`, and `/usr/local/bin/kleya` is on root's path, so root running `kleya` on a box executes a file `ec2-user` can replace. That is no new boundary only because `ec2-user` has passwordless `sudo` on these boxes. If that is ever taken away, this layout becomes a way from `ec2-user` to root and must change with it, for instance to a root-owned helper that installs a verified executable.

The [embedded template](../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) installs the shell, GitHub CLI, tmux, Rust, Node, jj, Python, uv and Claude Code. Remote installation uses network downloads.

1. `{% if install_ghostty_terminfo %} … {% endif %}` and `{% if install_dev_tools %} … {% endif %}` blocks wrap the terminfo install and the optional DNF Development Tools group respectively. The language and agent installers run independently of that group.
2. A heredoc supplies the embedded source to tic for system-wide installation.

```bash
{% if install_ghostty_terminfo %}
sudo dnf install -y ncurses
cat > /tmp/ghostty.terminfo <<'GHOSTTY_TERMINFO_EOF'
{{ ghostty_terminfo_source }}
GHOSTTY_TERMINFO_EOF
sudo tic -x -o /usr/share/terminfo /tmp/ghostty.terminfo
rm /tmp/ghostty.terminfo
{% endif %}
```

The [snapshot tests](../crates/kleya-core/tests/render_snapshot.rs) cover both Ghostty settings. The two SSH render paths use BootstrapVars::from_config to apply the switch before rendering, and the service renderer honors the same Ghostty switch.

---

Both extra line arrays render at the end of the script, pre before post.

## Encoding pipeline

Both encoders reject empty input with ConfigInvalid.

[crates/kleya-core/src/bootstrap/encode.rs](../crates/kleya-core/src/bootstrap/encode.rs) exposes two functions:

```rust
pub fn encode_user_data(raw: &str) -> Result<String>;             // default: gzip + base64
pub fn encode_user_data_passthrough(raw: &str) -> Result<String>; // override: base64 only
```

### Default (gzip + base64) path

Embedded renders use gzip before base64. Cloud-init decompresses the result. The compressed bytes determine whether the payload fits.

```
preflight: raw.len() <= USER_DATA_RAW_BYTES_MAX * 4   (64 KiB)
         → else Error::UserDataTooLarge { bytes: raw.len(), max: 64 KiB }
gzip:    Compression::best()
postflight: gz.len() <= USER_DATA_GZIP_BYTES_MAX      (16 KiB)
         → else Error::UserDataTooLarge { bytes: gz.len(), max: 16 KiB }
base64:  STANDARD engine
debug_assert!(b64.len() <= USER_DATA_BASE64_BYTES_MAX)
```

The 64 KiB raw preflight is a cheap short-circuit that refuses pathological inputs before allocating a gzip buffer. The 16 KiB gzip cap is the EC2-enforced limit on the compressed wire bytes.

### Passthrough (base64 only) path

Used when the operator supplies an override script via `bootstrap.user_data_path` (or `kleya template create --user-data <path>`). The script is read as UTF-8, base64-encoded, and sent verbatim — no templating, no gzip:

```
size:    raw.len() <= USER_DATA_RAW_BYTES_MAX        (16 KiB)
         → else Error::UserDataTooLarge { bytes: raw.len(), max: 16 KiB }
base64:  STANDARD engine
debug_assert!(b64.len() <= USER_DATA_BASE64_BYTES_MAX)
```

The 16 KiB cap is the operative EC2 limit when gzip is not in use. Invalid UTF-8 returns `Error::UserDataNotUtf8` at file read time.

### Size budget table

| Limit | Value | Where checked | Why |
|---|---|---|---|
| `USER_DATA_RAW_BYTES_MAX` | 16 KiB | passthrough path; preflight in gzip path (× 4) | Operative EC2 cap when the script is not gzipped |
| `USER_DATA_GZIP_BYTES_MAX` | 16 KiB | post-gzip in default path | EC2 enforced on the compressed bytes |
| `USER_DATA_BASE64_BYTES_MAX` | 21 848 | `debug_assert!` only | 4/3 × 16 KiB rounded up — sanity bound on the base64 form; not EC2-enforced (base64 is transport encoding) |

The [encoder tests](../crates/kleya-core/src/bootstrap/encode.rs) cover raw preflight,
gzip output and passthrough limits separately. The [render-to-encode regression](../crates/kleya-core/tests/render_snapshot.rs)
pads `extra_post_lines` beyond 64 KiB, renders the real template and expects
`Error::UserDataTooLarge` at preflight. Even highly compressible input must fail there.

---

## Override semantics

Launch reads `bootstrap.user_data_path` when creating a missing template. Explicit template create and update use `--user-data` or the default embedded render.

- Both paths read asynchronously with `tokio::fs::read` and require UTF-8. Invalid text returns `Error::UserDataNotUtf8`.
- Size + encoding checks still apply (passthrough path).
- Templating is skipped — the script is operator-supplied, byte-exact.
- `install_ghostty_terminfo` has no effect when an override is in use. If both are set, `LaunchService::render_user_data` logs `tracing::warn!("bootstrap.user_data_path is set; install_ghostty_terminfo has no effect")` when reading that override.

Legacy template rendering and passthrough remain unchanged. For service launches render the embedded setup per instance, retaining its toolchain and size checks. Pass the controller public ID, enrollment mode, public adapter parameters and unique public launch nonce. These values are public. Keep enrollment proof delivery separate from public parameters. Install the matching Linux Kleya release for the image architecture from the pinned `https://` or `s3://` URL (`s3://` requires `--enrollment secret` so the instance profile is attached), verify it on boot with `sha256sum -c` against the pinned 64-hex SHA-256 digest before executing, and install the systemd unit automatically. Enable it and queue startup without blocking cloud-final. Fail closed on missing artifacts or failed verification. Never embed machine files, job contents, grants or private keys. No external terminal is installed by default.

From instance creation deny all inbound connections at the provider firewall. Before package installation, stop, disable and mask the image's OpenSSH daemon and socket activation units, including applicable `ssh`, `sshd` and socket aliases. Skip SSH helper configuration. Verify again after package installation and on reboot. Fail readiness if an SSH listener remains or activation is possible. Absence of OpenSSH is valid. The firewall covers the interval before bootstrap runs. Images that require zero daemon runtime must ship with SSH disabled. No failure, recovery path or terminal adapter enables SSH automatically.

---

## End-to-end flow

```
config + flags ─▶ build BootstrapVars (or read override file)
                             │
                             ├──override set?──┐
                             │                  ▼
                             │       encode_user_data_passthrough(raw)
                             │                  │
                             ▼                  ▼
              render_with(SETUP_TEMPLATE, vars)      base64
                             │                  │
                             ▼                  │
              encode_user_data(rendered)        │
                             │                  │
                       gzip → base64            │
                             │                  │
                             ▼                  ▼
                            TemplateSpec.user_data_base64
                                          │
                                          ▼
                            ensure_default_template / template_create / template_update
                                          │
                                          ▼
                                       EC2 RunInstances
                                          │
                                          ▼
                                 cloud-init on the instance
```

The template diagram describes SSH launches. Service rendering passes gzip and base64 output directly to `ServiceLaunch.user_data_base64` and then `RunInstances`.

The pure functions `render` and `encode_user_data*` are called from both [commands/launch.rs](../crates/kleya-core/src/commands/launch.rs)'s `LaunchService::render_user_data` (for `ensure_default_template`) and the CLI's [dispatch.rs](../crates/kleya-cli/src/dispatch.rs)'s `build_template_spec` (for explicit `template create / update`). The two call sites use the same encoder so behaviour matches across the surface.

---

## Assumptions and open questions

**Assumptions**

- The target OS is Amazon Linux 2023. The script uses `dnf`, `sudo`, and `tic` from `ncurses`. Other distributions would need a different script — operator's responsibility via override.
- Cloud-init executes the script on first boot. Re-execution can fail on existing clone destinations or append duplicate shell settings.
- The Ghostty terminfo file at `assets/ghostty.terminfo` is generated from the pinned Ghostty revision. `tic -x` accepts it on AL2023.
- Operators using `--user-data <path>` know that their script will be executed verbatim by cloud-init; kleya does not lint shebangs or shell syntax.

**Decisions**

- *Embed the user-data and terminfo in the binary.* **Kept rendering local.** The remote installation still needs network access.
- *gzip by default, base64-passthrough for overrides.* **The 16 KiB EC2 cap is the binding constraint; gzip buys ~3-4× headroom on the canonical script.** Operator-supplied scripts are opaque, so we don't add gzip headers they may not expect — pass them through.
- *minijinja for templating.* **Lighter than full Jinja2 (no Python dep), supports the `{% if %}` blocks we need.** Template errors map to `Error::BootstrapRender` (exit 2).
- *Snapshot the rendered script with `insta`.* **A template change without a corresponding snapshot review is a CI failure.** The rendered shell is what runs on production boxes; any silent change to it is a regression risk.
- *Compression.* **Selected maximum gzip compression (level 9).** The compressed size determines whether the rendered payload fits.

**Open questions**

- (None at this stage.)
