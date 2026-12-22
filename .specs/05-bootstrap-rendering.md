# 05 — Bootstrap Rendering

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Cloud Node bootstrap rendering produces the user-data script executed via `cloud-init` on first boot. Shared script assets (`setup_devbox.sh.j2`, `ghostty.terminfo`, `service.sh`, `install_service.sh`) are embedded via `include_str!` in [`crates/kleya-bootstrap-assets/`](../crates/kleya-bootstrap-assets/), pure template rendering and gzip/base64 encoding live in [`crates/kleya-core/src/bootstrap/`](../crates/kleya-core/src/bootstrap/), and AWS EC2 Amazon Linux 2023 bootstrap assembly lives inside [`crates/kleya-node-aws/src/bootstrap.rs`](../crates/kleya-node-aws/src/bootstrap.rs).

---

## Responsibilities

1. Embed the base `setup_devbox.sh.j2` minijinja template, `ghostty.terminfo`, and Node install helpers as compile-time constants in `kleya-bootstrap-assets`.
2. Render the template via `kleya_core::bootstrap::render(&BootstrapVars)` and compose per-provider Node installation scripts inside each compute provider plugin (`kleya-node-aws` for AL2023).
3. Encode the script for cloud user-data transport (gzip + base64) while enforcing the 16 KiB compressed EC2 wire bound (`USER_DATA_GZIP_BYTES_MAX`) before provisioning.
4. Keep all bootstrap inputs strictly public — never embedding machine files, job contents, grants, or private keys.

---

## Embedded assets

[`crates/kleya-bootstrap-assets/src/lib.rs`](../crates/kleya-bootstrap-assets/src/lib.rs) embeds `SETUP_TEMPLATE` (`setup_devbox.sh.j2`), `GHOSTTY_TERMINFO` (`ghostty.terminfo`), `SERVICE_GUARD` (`service.sh`), and `SERVICE_INSTALL` (`install_service.sh`) via `include_str!`. A non-empty assertion test guards the embedded constants.

---

## Template body

Bootstrap rendering is owned by each compute provider plugin (for AWS EC2, `kleya-node-aws` rendering Amazon Linux 2023 user data) embedding a shared Node installation snippet from `kleya-bootstrap-assets`. The Node install step creates `/opt/kleya/bin` owned by the development user (`ec2-user` on AL2023), installs the verified `kleyad`, `kleya-noded`, and `kleya` binaries there (plus `kleya-enroll-aws` when `--enrollment secret` is selected, and `kleya-spaced` + `nfs-utils` when Spaces is enabled), links `/usr/local/bin/kleya` to `/opt/kleya/bin/kleya`, writes `/usr/local/libexec/kleyad-restore` and `/usr/local/libexec/kleyad-unconfirmed`, and enables two independent systemd units: `kleyad.service` (`ExecStart=/opt/kleya/bin/kleyad serve --system-node`) and `kleya-noded.service` (`ExecStart=/opt/kleya/bin/kleya-noded serve --system-node`), plus `kleya-spaced@.service` template support when Spaces is enabled. Neither restore hook runs as root. **Ownership.** Keeping `/opt/kleya/bin` writable by `ec2-user` introduces no new privilege boundary only because `ec2-user` has passwordless `sudo` on AL2023 boxes; if passwordless `sudo` is ever removed, installation must move to a root-owned verified installer helper.

The [embedded template](../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

---

## Encoding pipeline

[`crates/kleya-core/src/bootstrap/encode.rs`](../crates/kleya-core/src/bootstrap/encode.rs) compresses rendered scripts with gzip (`Compression::best()`) and base64-encodes the result while enforcing:

| Limit | Value | Where checked | Why |
|---|---|---|---|
| `USER_DATA_RAW_BYTES_MAX` | 16 KiB | preflight (× 4 = 64 KiB) in gzip path | Rejects pathological inputs before allocating gzip buffers |
| `USER_DATA_GZIP_BYTES_MAX` | 16 KiB | post-gzip | EC2-enforced ceiling on compressed user-data wire bytes |
| `USER_DATA_BASE64_BYTES_MAX` | 21 848 | `debug_assert!` only | 4/3 × 16 KiB rounded up — sanity bound on base64 output |

Empty inputs fail with `ConfigInvalid`; oversized scripts fail with `Error::UserDataTooLarge` (exit 1).

---

## Override semantics

Legacy SSH template rendering and passthrough overrides are removed. For cloud Node launches, the active `kleya-node-<provider>` plugin renders per-instance bootstrap user data retaining the 16 KiB gzip wire cap (`USER_DATA_GZIP_BYTES_MAX`) where applicable. Pass only public inputs: controller public `EndpointId`, enrollment mode, public delivery key identifier (for `secret` mode), enabled capability list, and unique public launch nonce. `kleya-node-aws` installs the matching Linux binaries (`kleyad`, `kleya-noded`, `kleya`, optional `kleya-enroll-aws`, optional `kleya-spaced`) from pinned `https://` or `s3://` URLs (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against pinned digests (all post-boot updates and `kleya cap` installs verify `blake3.sum` via `kleyad`), masks OpenSSH daemon/socket units, and enables `kleyad.service` and `kleya-noded.service` without blocking `cloud-final`. Fail closed on missing artifacts or failed verification. Never embed machine files, job contents, grants, or private keys. `kleyad.service` sets `MemoryMax=50%`, so a fault that exhausts memory restarts `kleyad` and does not take down the Node. It also sets `RuntimeDirectoryPreserve=restart`, because `/run/kleya` holds the control sockets of the other daemons, which do not restart with `kleyad`.

---

## End-to-end flow

```text
NodeLaunchSpec + [providers.aws] ─▶ kleya-node-aws Launch RPC
                                       │
                                       ▼
                     render AL2023 Node script + encode_user_data (gzip → base64)
                                       │
                                       ▼
                              EC2 RunInstances (no launch templates)
                                       │
                                       ▼
                        cloud-init → /opt/kleya/bin/* + systemd units
```

`kleya-node-aws` invokes the bootstrap renderer and encoder directly inside `Launch` (`node-provider/v1`) and submits the resulting base64 user data to EC2 `RunInstances` without creating launch templates.

---

## Assumptions and open questions

**Assumptions**

- For `kleya-node-aws`, the target OS is Amazon Linux 2023 with `dnf`, `sudo`, `sha256sum`, `systemd`, and `tic` from `ncurses`.
- Cloud-init executes user data once on first boot; post-boot software updates travel through `kleyad` (`kleya/core/1`).

**Decisions**

- *Embed user-data and terminfo assets in `kleya-bootstrap-assets`.* **Share pure template assets across compute provider plugins without network fetches during rendering.**
- *Maximum gzip compression (level 9).* **The 16 KiB EC2 compressed cap is the binding constraint.**
- *Snapshot rendered bootstrap scripts with `insta`.* **Any unintended change to the first-boot shell script fails CI immediately.**

**Open questions**

- (None at this stage.)
