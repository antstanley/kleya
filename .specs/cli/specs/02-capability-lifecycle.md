# 02 — Capability, Plugin Management and Multi-Binary Updates

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** cli

`kleya cap` and `kleya node provider` give users explicit control over which Tier 1 capabilities (`kleya-noded`, `kleya-spaced`) and Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) are installed and enabled on their workstation or on paired Nodes.

---

## Trusted plugin discovery (`capabilities.bin_dir`)

`kleya` discovers executables matching `kleya-<cap>d`, `kleya-node-<provider>`, and `kleya-auth-<name>` exclusively inside `capabilities.bin_dir` (defaulting to the directory of `current_exe`, fallback `~/.local/bin`), never searching arbitrary untrusted `PATH` directories. Before spawning any plugin binary, `kleya` verifies:

1. Both `bin_dir` and the executable are owned by the effective UID (or `root` for read-only system installs), are regular files (no symlink escaping `bin_dir`), and are not group- or world-writable (`mode & 0o022 == 0`).
2. Missing plugins never trigger silent downloads when `capabilities.auto_install = false`; `kleya` fails with `ConfigInvalid` (2) printing the exact `kleya cap enable <cap>` or `kleya node provider enable <provider>` command.

---

## Local and remote lifecycle operations

1. **`kleya cap list [--node HANDLE] [--json]`** queries `kleyad.sock` (`ListCapabilities`, or `RemoteCoreRequest::ListCapabilities` on `--node`) and prints `CapabilityStatus` records showing capability name, binary path, installed state, running state, revision, ALPN, and control socket.
2. **`kleya cap enable <cap> [--node HANDLE]`**:
   - Verifies `<cap>` is a known capability (`nodes`, `spaces`, or future registered capability) and resolves the target host's target triple (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`).
   - If `kleya-<cap>d` is absent (or older than `kleya`'s version), downloads `kleya-<cap>d-<target>.tar.xz` over TLS 1.3 with `X25519MLKEM768` preferred first, verifies length and `BLAKE3` digest against the matching release's `blake3.sum`, and installs it in `bin_dir` (locally) or pushes it via `CoreFrame::InstallCapability` (remotely, checking ELF/Mach-O format compatibility with the target `NodeKind`) followed by `CoreFrame::EnableCapability`.
3. **`kleya cap disable <cap> [--node HANDLE] [--force]`** stops the capability's service unit or background daemon cleanly (flushing dirty Space leases before stopping `kleya-spaced` unless `--force`), unregisters its ALPN from `kleyad`, and marks it disabled without deleting user data.
4. **`kleya node provider [list | enable <provider> | disable <provider> | update [<provider>]]`**:
   - `list` scans `bin_dir` for valid `kleya-node-<provider>` binaries, calls `DescribeProvider` (`node-provider/v1`), and prints `ProviderPluginStatus` records (including third-party plugins dropped into `bin_dir`).
   - `enable <provider>` downloads and verifies `kleya-node-<provider>-<target>.tar.xz` against `blake3.sum` for first-party providers (such as `aws`), or validates an already-present custom plugin binary in `bin_dir`.
   - `disable <provider>` removes it from the enabled provider list without deleting provider cloud state.
5. **`kleya update [--check] [--yes] [--version V] [--pre] [--json]`**:
   - Resolves the target release and verifies `blake3.sum` before `--check` exits 0 (emitting the `UpdatePlan` inside a `CliEnvelope` when `--json` is passed).
   - Builds an `UpdatePlan` of `BinaryUpdateEntry` records listing `kleya`, `kleyad`, and every locally installed first-party capability or plugin binary (`kleya-spaced`, `kleya-noded`, `kleya-node-aws`, `kleya-enroll-aws`), downloads and verifies all archives in the plan against `blake3.sum`, atomically swaps all binaries, stops `kleyad` if idle (leaving active `kleya-spaced` mounts running on their mapped inodes), and reminds the operator that paired Nodes can update via `kleya node update` or `kleya cap update --node`.

---

## Assumptions and open questions

**Assumptions**

- First-party binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) publish together in the same GitHub release with one `blake3.sum` asset.

**Decisions**

- *Trusted `bin_dir` discovery over arbitrary `PATH` lookup.* **Execute Tier 2 plugins only from `capabilities.bin_dir` after UID/permission checks.** Prevents Trojan binaries placed in a project directory or mutable `PATH` entry from intercepting cloud or auth invocations while still letting operators install third-party plugins explicitly.
- *Explicit enablement by default (`auto_install = false`).* **Require explicit opt-in before downloading additional capability or provider binaries.** Prevents surprising network fetches during ordinary CLI invocations while allowing power users to set `auto_install = true`.

**Open questions**

- (None at this stage.)
