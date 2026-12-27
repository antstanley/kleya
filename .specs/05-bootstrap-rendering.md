# 05 — Bootstrap Rendering

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Cloud Node bootstrap rendering produces the user-data script executed via `cloud-init` on first boot. Shared script assets (`setup_devbox.sh.j2`, `ghostty.terminfo`, `service.sh`, `install_service.sh`, `restart_rule.sh`, `restore_hooks.sh`, `container_account.sh`, `container_install.sh`) are embedded via `include_str!` in [`crates/kleya-bootstrap-assets/`](../crates/kleya-bootstrap-assets/), pure template rendering and gzip/base64 encoding live in [`crates/kleya-core/src/bootstrap/`](../crates/kleya-core/src/bootstrap/), and AWS EC2 Amazon Linux 2023 bootstrap assembly lives inside [`crates/kleya-node-aws/src/bootstrap.rs`](../crates/kleya-node-aws/src/bootstrap.rs).

---

## Responsibilities

1. Embed the base `setup_devbox.sh.j2` minijinja template, `ghostty.terminfo`, and Node install helpers as compile-time constants in `kleya-bootstrap-assets`.
2. Render the template via `kleya_core::bootstrap::render(&BootstrapVars)` and compose per-provider Node installation scripts inside each compute provider plugin (`kleya-node-aws` for AL2023).
3. Encode the script for cloud user-data transport (gzip + base64) while enforcing the 16 KiB compressed EC2 wire bound (`USER_DATA_GZIP_BYTES_MAX`) before provisioning.
4. Keep all bootstrap inputs strictly public — never embedding machine files, job contents, grants, or private keys.

---

## Embedded assets

[`crates/kleya-bootstrap-assets/src/lib.rs`](../crates/kleya-bootstrap-assets/src/lib.rs) embeds `SETUP_TEMPLATE` (`setup_devbox.sh.j2`), `GHOSTTY_TERMINFO` (`ghostty.terminfo`), `SERVICE_GUARD` (`service.sh`), `SERVICE_INSTALL` (`install_service.sh`), `RESTART_RULE_INSTALL` (`restart_rule.sh`), `RESTORE_HOOKS_INSTALL` (`restore_hooks.sh`), `CONTAINER_ACCOUNT` (`container_account.sh`), and `CONTAINER_INSTALL` (`container_install.sh`) via `include_str!`. A non-empty assertion test guards the embedded constants.

---

## Template body

Bootstrap rendering is owned by each compute provider plugin (for AWS EC2, `kleya-node-aws` rendering Amazon Linux 2023 user data) embedding a shared Node installation snippet from `kleya-bootstrap-assets`. The Node install step creates `/opt/kleya/bin` owned by the development user (`ec2-user` on AL2023), installs the verified `kleyad`, `kleya-noded`, and `kleya` binaries there (plus `kleya-enroll-aws` when `--enrollment secret` is selected, and `kleya-spaced` + `nfs-utils` when Spaces is enabled), links `/usr/local/bin/kleya` to `/opt/kleya/bin/kleya`, writes `/usr/local/libexec/kleyad-restore` and `/usr/local/libexec/kleyad-unconfirmed`, installs the [restart rule](#restart-rule), and enables two independent systemd units: `kleyad.service` (`ExecStart=/opt/kleya/bin/kleyad serve --system-node`) and `kleya-noded.service` (`ExecStart=/opt/kleya/bin/kleya-noded serve --system-node`, in `kleya.slice`, which limits [the memory of all programs](nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) to `NODE_PROGRAMS_MEMORY_PERCENT` (85)), plus the template unit `kleya-spaced@.service` (`ExecStart=/opt/kleya/bin/kleya-spaced serve --system-node --space %i`, with the [limit on `malloc` arenas](spaces/specs/06-ipc-and-daemon.md#daemon-lifecycle-and-unmounted-worker-mode) in its environment) when Spaces is enabled. No instance of the template is enabled: `kleyad` starts the daemon of a Space when it is attached, and of each Space with a local store when `kleyad` itself starts. Neither restore hook runs as root. **Ownership.** Keeping `/opt/kleya/bin` writable by `ec2-user` introduces no new privilege boundary only because `ec2-user` has passwordless `sudo` on AL2023 boxes; if passwordless `sudo` is ever removed, installation must move to a root-owned verified installer helper. The restart rule adds nothing to this, because it runs only `/usr/bin/systemctl` as root and the units it restarts run as `ec2-user`.

The [embedded template](../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, Codex, and optionally `xterm-ghostty` terminfo via `tic`. It sets `hasCompletedOnboarding` in `~/.claude.json` and keeps the other fields, which the installer of Claude Code may have written, because Claude Code otherwise shows its login screen even if the environment has a token. The installer of Codex runs only if it was downloaded whole. If it fails, or takes longer than five minutes and is killed, or if this setting fails, the bootstrap removes what an unfinished installation left, goes on and writes a warning to its log. Another harness is installed by a `RemoteJob` into `~/.local/bin`, which is on the `PATH` of [programs](nodes/specs/03-process-io-and-terminals.md#environment-of-programs).

### Restart rule

`kleyad` runs as `ec2-user`, and systemd does not let that account restart a system unit. Amazon Linux 2023 has `sudo` and no polkit, so the script installs a sudo rule, `/etc/sudoers.d/90-kleya-restart`, owned by root with mode `0440`, before it starts the units:

```text
ec2-user ALL=(root) NOPASSWD: /usr/bin/systemctl ^restart -- kleya-[a-z][a-z0-9-]{0,31}d(@[a-z0-9][a-z0-9-]{0,62})?[.]service$
```

- **What it allows.** `systemctl restart -- UNIT` as root, for one unit named `kleya-<cap>d.service` or `kleya-<cap>d@<instance>.service`. `<cap>` has the grammar of `CapabilityName` and `<instance>` that of `SpaceName`. A restart starts a stopped unit. A unit that does not exist cannot be started, and creating one takes root. An instance of an installed template, such as `kleya-spaced@.service`, can be started under any valid name, and runs as `ec2-user`.
- **What it does not allow.** Every other action (`start`, `stop`, `enable`, `disable`, `mask`, `reload`, `edit`), option and argument, `kleyad.service`, more than one unit, and any name with a space, slash or glob character. sudo compares the whole argument list with the anchored expression, and resets the environment.
- **Whom it allows.** The account, not the program. sudo cannot tell `kleyad` from another process of `ec2-user`, so a job that runs as `ec2-user` can restart the same units. It could already end those daemons, which run under its own account.
- **What else the account may do.** The stock image also gives `ec2-user` passwordless sudo for everything (`/etc/sudoers.d/90-cloud-init-users`). The rule does not restrict that. It keeps restarts working where that right is removed, and it documents the only one that `kleyad` uses. Mounting a Space needs `mount` and `umount` through sudo in addition.
- **Check.** `visudo -cqf` accepts the file before it is installed. If it does not, the bootstrap fails, because a broken file could disable sudo.

[`04-supervision-and-updates.md`](core/specs/04-supervision-and-updates.md#rights-to-control-units) describes how `kleyad` uses the rule.

---

## Containers

A Node in a container uses the same assets without systemd, `cloud-init` or the SSH units. [`container.rs`](../crates/kleya-node-aws/src/container.rs) renders two scripts for Amazon Linux 2023. No backend uses them yet.

- **Install**, once and as root: the packages, after `microdnf swap -y microdnf-dnf dnf` where only `microdnf` exists, the account `ec2-user` with the `sudo` rights of the EC2 image, the [development environment](#template-body) unless the operator has chosen an image, the pinned binaries, `kleyad-restore`, `kleyad-unconfirmed`, `noded.json` and `supervise.json`. It fetches the binaries over HTTPS and compares their SHA-256 digests. An `s3://` address is refused, because a container has no credentials at that time. `kleyad` and `kleya-enroll-aws` are also, or only, in `/usr/local/libexec/kleya`, which belongs to root, because root runs them. The script empties `/etc/machine-id`.
- **Start**, at each start of the container: `kleya-enroll-aws identify`, then `exec kleyad supervise`, which [runs the daemons](core/specs/04-supervision-and-updates.md#supervision-without-systemd).

Neither holds anything about a single launch, and both are public.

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

Legacy SSH template rendering and passthrough overrides are removed. For cloud Node launches, the active `kleya-node-<provider>` plugin renders per-instance bootstrap user data retaining the 16 KiB gzip wire cap (`USER_DATA_GZIP_BYTES_MAX`) where applicable. Pass only public inputs: controller public `EndpointId`, enrollment mode, public delivery key identifier (for `secret` mode), enabled capability list, and unique public launch nonce. `kleya-node-aws` installs the matching Linux binaries (`kleyad`, `kleya-noded`, `kleya`, optional `kleya-enroll-aws`, optional `kleya-spaced`) from the URLs of the launch request, which are those of [the release of `kleya`](cli/specs/02-capability-lifecycle.md#first-boot-digests) or `https://` or `s3://` URLs from `[providers.aws.artifacts]` (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against the digests that came with them (all post-boot updates and `kleya cap` installs verify `blake3.sum` via `kleyad`), masks OpenSSH daemon/socket units, and enables `kleyad.service` and `kleya-noded.service` without blocking `cloud-final`. Fail closed on missing artifacts or failed verification. Never embed machine files, job contents, grants, or private keys. `kleyad.service` sets `MemoryMax=50%`, so a fault that exhausts memory restarts `kleyad` and does not take down the Node. It also sets `RuntimeDirectoryPreserve=restart`, because `/run/kleya` holds the control sockets of the other daemons, which do not restart with `kleyad`.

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

- For `kleya-node-aws`, the target OS is Amazon Linux 2023 with `dnf`, `sudo` 1.9.10 or later (which introduced regular expressions in rules), `sha256sum`, `systemd`, and `tic` from `ncurses`.
- Cloud-init executes user data once on first boot; post-boot software updates travel through `kleyad` (`kleya/core/1`).

**Decisions**

- *Embed user-data and terminfo assets in `kleya-bootstrap-assets`.* **Share pure template assets across compute provider plugins without network fetches during rendering.**
- *Maximum gzip compression (level 9).* **The 16 KiB EC2 compressed cap is the binding constraint.**
- *Snapshot rendered bootstrap scripts with `insta`.* **Any unintended change to the first-boot shell script fails CI immediately.**

- *sudo rule instead of polkit.* **Use what the image has.** polkit could compare the unit, the action and even the calling service, but it is not on the image, and a package would be one more thing to install and update on every Node. Naming the calling service would not add a boundary either, because the account that runs `kleyad` can replace the `kleyad` binary.
- *Regular expression instead of a wildcard.* **Anchor the whole argument list.** A `*` in a sudo rule also matches spaces and slashes, so it would admit further units and options.
- *All capability services in one rule.* **Do not list the units.** Every `kleya-<cap>d` service follows one naming scheme, and a capability added later needs no change on existing Nodes.

**Open questions**

- (None at this stage.)
