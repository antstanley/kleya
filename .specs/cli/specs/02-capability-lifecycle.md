# 02 — Capability, Plugin Management and Multi-Binary Updates

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** cli

`kleya cap` and `kleya node provider` give users explicit control over which Tier 1 capabilities (`kleya-noded`, `kleya-spaced`) and Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) are installed and enabled on their workstation or on paired Nodes.

---

## Trusted plugin discovery (`capabilities.bin_dir`)

`kleya` discovers executables matching `kleya-<cap>d`, `kleya-node-<provider>`, and `kleya-auth-<name>` exclusively inside `capabilities.bin_dir` (defaulting to the directory of `current_exe`, fallback `~/.local/bin`), never searching arbitrary untrusted `PATH` directories. Before spawning any plugin binary, `kleya` verifies:

1. Both `bin_dir` and the executable are owned by the effective UID (or `root` for read-only system installs), are regular files (no symlink escaping `bin_dir`), and are not group- or world-writable (`mode & 0o022 == 0`).
2. Missing plugins never trigger silent downloads when `capabilities.auto_install = false`; `kleya` fails with `ConfigInvalid` (2) printing the exact `kleya cap enable <cap>` or `kleya node provider enable <provider>` command.

---

## Release binaries

`RELEASE_BINARIES` in `kleya-cli` lists the binaries a Kleya release publishes. It is the only source of archive names, for updates and for installs.

| Binary | Cargo package | Archive | Path inside the archive |
|---|---|---|---|
| `kleya` | `kleya-cli` | `kleya-cli-<target>.tar.xz` | `kleya-cli-<target>/kleya` |
| `kleyad` | `kleya-daemon` | `kleya-daemon-<target>.tar.xz` | `kleya-daemon-<target>/kleyad` |
| `kleya-noded` | `node-daemon` | `node-daemon-<target>.tar.xz` | `node-daemon-<target>/kleya-noded` |
| `kleya-spaced` | `space-daemon` | `space-daemon-<target>.tar.xz` | `space-daemon-<target>/kleya-spaced` |
| `kleya-node-aws` | `kleya-node-aws` | `kleya-node-aws-<target>.tar.xz` | `kleya-node-aws-<target>/kleya-node-aws` |
| `kleya-enroll-aws` | `kleya-enroll-aws` | `kleya-enroll-aws-<target>.tar.xz` | `kleya-enroll-aws-<target>/kleya-enroll-aws` |

- `cargo-dist` names an archive after its package. CI fails when this table and the output of `dist manifest` differ in any binary, package or target.
- Every release binary answers the single argument `--version` with `<binary> <version>` and exits 0. `kleya` uses this to learn the version of an installed binary and to check a downloaded one. An installed binary that answers anything else counts as another version.
- `kleya` runs an installed binary only after the [trust check](#trusted-plugin-discovery-capabilitiesbin_dir). One that fails it ends the command with `Io` (74), and nothing is downloaded or replaced.
- Any other `kleya-<cap>d`, `kleya-node-<provider>`, `kleya-enroll-<provider>` or `kleya-auth-<name>` is a third-party binary. `kleya` never downloads or replaces one.

---

## First-boot digests

A launched Node downloads its binaries on first boot and checks them with `sha256sum`, before any kleya program runs there. `kleya` finds the digests itself:

1. `kleya` compares the commit of the release `v<its own version>` with its own revision. If there is no such release, the commit differs, or `kleya` was built from uncommitted changes, it is a development build. A release that cannot be read is `Io` (74), and `kleya` is not taken for a development build.
2. It downloads `SHA256SUMS` of that release over the same TLS client as [release verification](../../core/specs/04-supervision-and-updates.md#atomic-updates-and-capability-push-kleyacore1), at most `RELEASE_SUMS_BYTES_MAX` (65,536) bytes.
3. It takes the entries `<binary>-<target>` for `kleyad`, `kleya-noded`, `kleya`, `kleya-spaced` and `kleya-enroll-aws` on both Linux targets, and passes them as `release_artifacts` in `launch`. Each has the URL `https://dl.kleya.dev/releases/v<version>/<binary>-<target>` and its digest. A missing entry is `Io` (74).

`[providers.<name>.artifacts]` has a table for `arm64` and one for `x86_64`. Each replaces the release for its architecture as a whole, and is meant for development builds. With both, `kleya` does not look for the release and passes no `release_artifacts`. A development build without either fails with `ConfigInvalid` (2), which says so, because a Node with a release binary would announce another revision and be refused. `kleya` checks this before it starts the plugin.

---

## Local and remote lifecycle operations

1. **`kleya cap list [--node HANDLE] [--json]`** queries `kleyad.sock` (`ListCapabilities`, or `RemoteCoreRequest::ListCapabilities` on `--node`) and prints `CapabilityStatus` records showing capability name, binary path, installed state, running state, revision, ALPN, and control socket.
2. **`kleya cap enable <cap> [--node HANDLE]`**:
   - Verifies `<cap>` is a known capability (`nodes`, `spaces`, or future registered capability) and resolves the target host's target triple (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`).
   - Locally, installs the release binary from the release of `kleya`'s own version if it is absent or reports another version, and prints `installed`, `replaced` or `already at <version>`. The archive is downloaded over TLS 1.3 with `X25519MLKEM768` preferred first and verified by length and `BLAKE3` digest against that release's `blake3.sum`. A present third-party binary is only trust-checked. An absent one is `ConfigInvalid` (2), because Kleya does not publish it. So is a capability whose daemon would have the name of another one's release binary, as `node` would that of `nodes`.
   - `bin_dir` is created with mode `0700` if it does not exist and must otherwise pass the trusted `bin_dir` check, before anything is downloaded. The new binary is staged in `bin_dir`, must answer `--version` with the expected line, and is then renamed into place. A failed install leaves no file under the binary's name, and an existing binary as it was.
   - With `--node`, pushes the binary from `bin_dir` via `CoreFrame::InstallCapability` when it is trusted and in the executable format of the Node's operating system, then sends `CoreFrame::EnableCapability`. Otherwise it only enables the capability, and says on stderr that no binary was pushed and why. The Node enables a unit only as far as [its rights](../../core/specs/04-supervision-and-updates.md#rights-to-control-units) go. On a launched Node that suffices for `nodes`, whose unit is enabled at launch, and for `spaces`, which needs only its binary there.
   - **`kleya cap update [<cap>] [--node HANDLE]`** does the same for one capability or for every enabled one. Naming a third-party capability is `ConfigInvalid` (2). Without a name, third-party capabilities are skipped with a note on stderr. With `--node`, a missing, untrusted or unsuitable local binary of any of them is `ConfigInvalid` (2) and nothing is sent.
3. **`kleya cap disable <cap> [--node HANDLE] [--force]`** stops the capability's service unit or background daemon cleanly (unmounting each local Space, with `--force` if given, naming each local store that is kept, and stopping with the error of the first that fails), unregisters its ALPN from `kleyad`, and marks it disabled without deleting user data. A launched Node refuses this with `Io` (74), and the message names the command to run on the Node, or for `spaces` the units of its Spaces.
4. **`kleya node provider [list | enable <provider> | disable <provider> | update [<provider>]]`**:
   - `list` scans `bin_dir` for valid `kleya-node-<provider>` binaries, calls `DescribeProvider` (`node-provider/v1`), and prints `ProviderPluginStatus` records (including third-party plugins dropped into `bin_dir`) with the [backends](../../nodes/specs/05-compute-provider-plugins.md#backends) of each. A plugin that does not start, ends without an answer, refuses the request or sends a reply that is not valid is left out, and stderr says why.
   - `enable <provider>` and `update [<provider>]` treat `kleya-node-<provider>` as `kleya cap enable` and `kleya cap update` treat a local capability binary. `enable` then calls `DescribeProvider`.
   - `disable <provider>` removes it from the enabled provider list without deleting provider cloud state.
   - [`setup <provider>`](01-command-tree.md#provider-setup) is specified with the command tree.
5. **`kleya update [--check] [--yes] [--version V] [--pre] [--json]`**:
   - **Target.** The release that `--version` names. Without it, the newest eligible release, unless that is older than the running `kleya`. If there is no target, the command says so, compares no other binary and exits 0.
   - **Plan.** Compares `kleya` and each release binary present in `capabilities.bin_dir` with the target version, wherever `kleya` itself is installed. The `UpdatePlan` has one `BinaryUpdateEntry` for each: `unchanged` if it reports the target version, `stage-only` for `kleya-spaced` while Spaces are mounted, else `replace`. `kleya` being current does not end the command while another binary is not. Third-party binaries are named on stderr as left unchanged.
   - **Missing binary.** Every binary to be replaced must have its archive among the release's assets and in its `blake3.sum`. If one does not, the command fails with `Io` (74), names the binaries and archives that are missing, and replaces nothing. `--check` applies the same rule.
   - **`--check` and `--json`.** `--check` prints one line per entry and stops. The confirmation names every binary to be replaced and the target version. With `--json`, stdout carries exactly one `UpdatePlan` in a `CliEnvelope`, printed by `--check` at once and otherwise after the last replacement. Every other message goes to stderr.
   - **Prepare, then replace.** Downloads, verifies, unpacks and stages every binary beside its destination, and requires each staged file to answer `--version` with the target version. Only when all have passed are they renamed into place, `kleya` last. An interrupt before the first rename replaces nothing and returns `UserAborted` (10). The renames are not interruptible.
   - **Partial failure.** If a rename fails, the command stops with `Io` (74) and names the binaries it replaced and those it did not. Running it again completes the update, because each binary's own version decides what is left. If only flushing a directory to disk fails after the last rename, the command returns `Io` (74) too, and says that every new binary is in place.
   - After replacing anything, stops `kleyad` if idle (leaving active `kleya-spaced` mounts running on their mapped inodes), and tells the operator to run `kleya node update HANDLE` for each paired Node, which must happen before any other command reaches a Node of another revision.
6. **`kleya node update HANDLE [--core-binary FILE] [--binary FILE]`** brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of this `kleya`. It needs no revision override. A binding that is not `paired` is refused with `ConfigInvalid` (2).
   - The local `kleyad` must run the revision of `kleya`. Otherwise the command fails with `Io` (74) and names `kleya daemon stop`.
   - `CoreFrame::Park` with `allow_revision_mismatch` completes the handshake and returns the Node's `node_revision`. `kleyad` is pushed only if that differs.
   - `--core-binary` or `bin_dir/kleyad`, and `--binary` or `bin_dir/kleya-noded`, name the files. Every file that will be pushed is checked before the first push: 1 to 268,435,456 bytes, in the executable format of the Node's operating system. A file from `bin_dir` must also pass the [trust check](#trusted-plugin-discovery-capabilitiesbin_dir). A missing, untrusted or unsuitable file is `ConfigInvalid` (2), and the message names the flag to pass.
   - A push that fails with `io`, or that the Node refuses, ends the command with `Io` (74) and the reason. After `InstallCore` is accepted or fails with `stale`, `kleya` repeats the `Park` request `CORE_UPDATE_POLL_SECONDS` (2) after each failed attempt, for at most `CORE_UPDATE_CONFIRM_SECONDS_MAX` (240) in all. A session that announces any other revision counts as a failed attempt. Only `stale` and `io` errors of these attempts are retried, so a connection lost during the handshake does not end the wait. Any other error does and is reported, for example `unauthorized` when the Node is revoked meanwhile. The answer from the new revision ends the Node's probation. If it does not come, the command fails with `Io` (74), names the revision the Node last announced or says that it did not return, and does not push `kleya-noded`.
   - `kleya-noded` then travels as `CoreFrame::InstallCapability` with `restart-unit`.
   - Success prints `updated kleyad on <host_id> from <old> to <new>`, or `kleyad on <host_id> already runs <revision>`, then `updated kleya-noded on <host_id>`.
   - Interrupting the wait returns `UserAborted` (10). The Node restores its previous `kleyad` unless a controller command reaches it before the probation ends. Running the command again is safe.
   - Restarting `kleyad` ends open sessions on the Node. Mounted Spaces and [tasks](../../nodes/specs/07-tasks.md) keep running. A task keeps the supervisor of the revision that started it.

---

## Assumptions and open questions

**Assumptions**

- First-party binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) publish together in the same GitHub release with one `blake3.sum` asset.
- Renaming a staged file over its destination in the same directory rarely fails once staging there has succeeded.

**Decisions**

- *`kleya` resolves the digests.* **Not the plugin.** `kleya` already has the release client, and every provider gets the digests without one of its own.
- *Trust in `SHA256SUMS`.* **The same as in `blake3.sum`: TLS to the release host.** The digests are as good as the update path and no better. Checking the Sigstore bundle would improve both and is a separate change.
- *Trusted `bin_dir` discovery over arbitrary `PATH` lookup.* **Execute Tier 2 plugins only from `capabilities.bin_dir` after UID/permission checks.** Prevents Trojan binaries placed in a project directory or mutable `PATH` entry from intercepting cloud or auth invocations while still letting operators install third-party plugins explicitly.
- *Explicit enablement by default (`auto_install = false`).* **Require explicit opt-in before downloading additional capability or provider binaries.** Prevents surprising network fetches during ordinary CLI invocations while allowing power users to set `auto_install = true`.
- *Table instead of renamed packages.* **Map binary to package in one checked table.** `dist` offers no archive name setting, and renaming four crates would touch every manifest and import for the same result. The check against `dist manifest` catches a renamed, added or dropped binary.
- *Missing binary is an error, not a warning.* **Refuse the whole update.** The binaries speak one protocol revision, so a partly updated workstation does not work, and a warning is lost in scripts. An operator who no longer wants a binary deletes it and runs the command again.
- *Compare versions, not revisions.* **`<binary> --version` decides.** It is how `kleya` already compares itself with a release. Two source builds of one version count as equal.
- *`kleya` is replaced last.* **Its version never runs ahead of the others.** After a failure, `kleya --version` still shows the old release.
- *One command updates both Node daemons.* **`kleya node update` pushes `kleyad` before `kleya-noded`.** A controller admits only an update to a Node of another revision, so `kleya-noded` cannot be pushed first.
- *Equal revisions are not pushed.* **Compare revisions, not builds.** Two uncommitted builds of one commit share a revision, so replacing one `kleyad` with the other needs a commit.
- *Files, not downloads.* **`kleya node update` takes files from `bin_dir` or from flags.** The Node does not report its target triple, so `kleya` cannot choose a release archive for it.

**Open questions**

- `capabilities.auto_install` is parsed but nothing reads it. Should `kleya` install missing binaries through this path when it is set, or should the option go?
- Should `kleya node update` download the release archives for the Node's target when `bin_dir` holds another platform's binaries? It would need the Node to report its target triple after the handshake. Until then a macOS workstation passes both files for a Linux Node.
