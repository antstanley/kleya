# Change: Let Kleya update itself and push a new service to a box

**Status:** Merged · **Merged:** 2026-12-20 · **Date:** 2026-12-16 · **Owner:** Ant Stanley · **Target:** Repo-wide

Add `kleya update` (alias `upgrade`), which replaces the running executable with a published release after a confirmation, and `kleya remote update`, which moves the service on a paired box to the controller's revision over the existing iroh connection.

## Motivation

The CLI and the service on a box must be built from the same revision, and a command to a box of another revision is refused. A box installs its service once, at launch. It has no ingress and no SSH, and its service runs as `ec2-user` from a directory only root can write. So every update or rebuild of the CLI strands every box it launched: the only remedies were a new box or `KLEYA_ALLOW_REVISION_MISMATCH=1` and a hand-made replacement. Updating the CLI itself meant running the installer script again.

**Default behavior.** Nothing changes for a command that is not one of the two new ones. A box launched from this revision on runs its service from `/opt/kleya/bin/kleya`, owned by `ec2-user`, with `/usr/local/bin/kleya` a link to it. A box launched earlier cannot take a pushed update. Releases gain one asset, `blake3.sum`.

## Affected spec pages

| Page | Change |
|---|---|
| [CLI](../../02-cli-surface.md) | Subcommands, Exit codes |
| [Bootstrap](../../05-bootstrap-rendering.md) | Template body |
| [Errors](../../07-error-model.md) | Exit-code mapping |
| [Testing](../../08-testing.md) | Regression coverage |
| [12-remote-service.md](../../12-remote-service.md) (from the [remote service change](2026-12-14_remote_service.md)) | New section: Updating the service |

## Proposed changes

### `.specs/02-cli-surface.md` → Subcommands (Add)

> ### `kleya update` (alias `upgrade`)
>
> `kleya update [--check] [--yes|-y] [--version <V>] [--pre]`. Runs before configuration and credentials are loaded and uses neither.
>
> 1. Read the releases of `antstanley/kleya` from the GitHub API, or the one release `--version` names. `KLEYA_UPDATE_API_URL` names another HTTPS endpoint with the same API.
> 2. Pick the highest semantic version among releases that are not drafts. A prerelease, by its version or by GitHub's mark, is a candidate only if the running version is a prerelease or `--pre` is given. Without `--version` only a version higher than the running one is installed. With it, any other version is.
> 3. Print `current:` and `available:` lines. With `--check`, stop with status 0.
> 4. Check the executable: resolve `current_exe` through symbolic links, refuse one under a package manager's tree (Homebrew, Nix, snap, `/usr/bin`, `/bin`, `/usr/sbin`), and stage a file beside it to prove the directory is writable. Refuse a target outside the four the release builds.
> 5. Confirm. `--yes` agrees. Otherwise, if stdin is not a terminal fail with status 2 and change nothing. Otherwise ask, default no. A refusal is status 10.
> 6. Download `kleya-cli-<target>.tar.xz` and verify its length and BLAKE3 digest against `blake3.sum` of the same release. A release without `blake3.sum`, or without a line for the archive, is refused. There is no fallback to SHA-256 and no unverified install. HTTPS only, at most five redirects, none to another scheme.
> 7. Unpack only `kleya-cli-<target>/kleya` with the system `tar`. Copy it beside the running executable and give it that file's mode. Run the copy with `--version` and require `kleya <version>`. It is run there and not where it was unpacked, because a temporary directory may be mounted `noexec`.
> 8. Flush the copy, rename it over the executable and flush the directory.
> 9. Stop the local daemon if it is idle, and tell the operator that boxes need `kleya remote update`.
>
> ### `kleya remote update <handle> [--binary <file>]`
>
> Push the service of this build's revision to a paired box. See [Updating the service](../../12-remote-service.md#updating-the-service).
>
> ### `kleya service revision`
>
> Print the revision the executable is built from. A box runs this on a pushed executable before accepting it.

### `.specs/12-remote-service.md` → Updating the service (Add)

> **The exchange.** A service opens its control stream with its revision announcement and its greeting. The controller answers with its own announcement. Where it would then send its first frame it may send an update request instead. The exchange is frozen like the announcement: every revision from this one on speaks it identically, and it shares no encoding with the frames.
>
> ```text
> controller  FF 4B 55 01                      the request
> service     status, length, text             00 and its target triple, or 01 and a reason
> controller  size (u64), BLAKE3 (32 bytes), revision (as announced), then the executable
> service     status, length, text             00 and "restarting", or 01 and a reason
> ```
>
> Numbers are big-endian. A text is one length byte and that many bytes of printable ASCII or spaces. A frame starts with the high byte of a length of at most 64 KiB, which is zero, so the request cannot be read as a frame. The ALPN must not be renamed for a change to the frames, which the revision check already covers, because a new name would cut boxes off from this exchange.
>
> **Who may ask.** The transport has authenticated the dialer as the paired service and the listener as its controller before either reads anything. The service takes the request only if its binding is paired. The controller sends it only to the endpoint its record is paired with. Nothing else is done on that connection: no frame of a service of another revision is parsed (the greeting is skipped by its length), and the check that refuses a session across revisions is unchanged.
>
> **What the box checks.** The size is between 1 byte and 256 MiB. The bytes arrive whole and their BLAKE3 digest is the one announced. The file, written beside the running executable and closed, runs on the box and prints the announced revision for `service revision`. Only then is anything changed. Any failure leaves the service as it was and is reported to the controller as a reason.
>
> **The swap.** The running executable is hard-linked to `kleya.previous`, unless an executable still on probation is being replaced, in which case the earlier `kleya.previous` is kept. `kleya.pending` is written atomically. The new file takes the old one's mode, is flushed and renamed over the executable, and the directory is flushed. The service answers, closes its endpoint, releases its state lock and executes the new executable in place with `service`. The process ID and the unit's control group are unchanged, so programs the service started keep running. A service serves one connection at a time, so no operation is in progress. Before it executes the new executable the service waits, for at most eight seconds, until every program of an earlier command that was told to end has ended or been killed. The thread that kills one that ignores the signal would not survive the execution, and the program would then run for as long as the unit does.
>
> **Probation and rollback.** A service that starts with `kleya.pending` present is on probation for two minutes. Completing a pairing handshake with its controller removes the mark. If the time passes first the service exits with an error. A service that was confirmed ignores a mark that appears later: that one belongs to the next executable pushed. A service that starts removes staged files a killed predecessor left beside the executable. The unit's `ExecStartPre=/usr/local/libexec/kleya-restore` step, a shell script written at launch, runs before every start: if `kleya.pending` exists it moves `kleya.previous` back into place and removes the mark. So a pushed service that fails to start, crashes early or is never seen working is replaced by the last service that was. If the in-place execution itself fails, the old process restores the previous executable and exits for the unit to restart. A unit is started again only after a failure, so a pushed service that exits cleanly while on probation would leave the box without a service. The unit's `ExecStopPost=/usr/local/libexec/kleya-unconfirmed` step, run as `ec2-user` after every stop, exits with status 1 while `kleya.pending` exists. That makes the stop a failure, the unit starts again and the restore step puts the previous service back and removes the mark, so the step fails at most once per push. systemd does not restart a unit that was stopped by `systemctl stop`: stopped during a probation the unit ends as failed and stays stopped, and its next start restores the previous service. A stop without the mark, which includes that of a revoked service, is unchanged.
>
> **The controller.** `remote update` requires a paired record. Without `--binary` it first checks through the API that the tag of its own version names the commit of its own revision, and otherwise fails before connecting, naming `--binary`. It stops the local daemon (failing if a command is using it), binds the endpoint itself and waits for the box. If the box announces the controller's revision nothing is sent, the pairing handshake is completed on that connection and the status is 0. The handshake matters: the service may be one an interrupted `remote update` left on probation, and reporting it as running without confirming it would let the box restore its previous service. Otherwise it sends the request, reads the target, obtains the executable (the file, or the release archive for that target, verified as `kleya update` does), sends it and reads the verdict. It then waits up to four minutes for the box to dial again. A dial announcing the controller's revision is taken through the normal pairing handshake, which ends the probation, and the command prints `updated <id> from revision <a> to <b> (<target>)`. A dial announcing any other revision means the previous service was restored and is an error, as is no dial in time. Both are status 74.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

> The service install step creates `/opt/kleya/bin` owned by `ec2-user`, installs the verified executable there with that owner, links `/usr/local/bin/kleya` to it, writes `/usr/local/libexec/kleya-restore` and adds it to the unit as an `ExecStartPre` step after the SSH check. `ExecStart` is `/opt/kleya/bin/kleya service`. It also writes `/usr/local/libexec/kleya-unconfirmed` and adds it to the unit as an `ExecStopPost` step. Neither step runs as root. **Ownership.** The executable and its directory are writable by `ec2-user`, and `/usr/local/bin/kleya` is on root's path, so root running `kleya` on a box executes a file `ec2-user` can replace. That is no new boundary only because `ec2-user` has passwordless `sudo` on these boxes. If that is ever taken away, this layout becomes a way from `ec2-user` to root and must change with it, for instance to a root-owned helper that installs a verified executable.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> `kleya update` without `--yes` and without a terminal is `ConfigInvalid` (2). Declining is `UserAborted` (10). Every failed download, verification, replacement or push is `Io` (74).

### `.specs/08-testing.md` → Regression coverage (Add)

> - Release selection, digest parsing, download verification and every refusal run against a loopback HTTP server. No test reaches GitHub.
> - The update exchange's encoding is pinned byte for byte. The box's side is tested over in-memory streams for each refusal, checking that the executable and its directory are unchanged, and the restore step is run as the unit runs it, extracted from the install script.
> - Push, refusal, a service that predates updates, a restored service and a box that never returns run over real loopback connections. Probation and its end run through the production service loop.

## Type changes

None in the canonical schema. On the wire, `kleya/remote/2` gains the update request described above. No frame changes.

## Implementation notes

1. `crates/kleya-cli/src/update/` holds the release client (`release.rs`), unpacking (`archive.rs`), replacement (`install.rs`) and the command (`mod.rs`). `crates/kleya-cli/src/remote/update.rs` is the exchange and the box's side, `push.rs` the controller's side. `pairing.rs` tells a request from a frame by its first byte.
2. `reqwest`, `rustls`, `semver` and `blake3` become direct dependencies. All four were already in the lockfile, so no crate is added. No xz decoder or tar reader is added: the system `tar` unpacks the archive, as the installer script does.
3. The release workflow gains a hand-written step that writes `blake3.sum`. `dist` has no BLAKE3 checksum, so the step must be carried over after `dist generate`.
4. The pinned artifact a box installs at launch is still verified with `sha256sum`, which Amazon Linux ships. That check is not part of updating.

## Merge plan

1. Apply the blocks above after the [remote service change](2026-12-14_remote_service.md) has created `12-remote-service.md`. Update page dates.
2. Mark this proposal Merged with its merge date, move it to `changes/merged/` and update its relative links.

## Assumptions and open questions

- *Digest.* **BLAKE3 only, by the owner's decision.** A release without `blake3.sum` is refused. That includes `v0.1.0-rc.1` to `v0.1.0-rc.4`, which remain installable with their installer script.
- *Authenticity.* The digest is served from the same release as the archive. It detects damage and substitution in transit, not a tampered release. The pipeline produces no signature or attestation. Enabling `dist`'s GitHub attestations and checking them here is the natural next step.
- *Boxes launched earlier.* They cannot be updated in place and must be relaunched. No compatibility path is provided for them.
- *Which executable is pushed.* The release of the controller's version for the target the box names, or `--binary`. A controller cannot push its own executable in general, since its platform need not be the box's.
- *Same revision, different build.* A box that announces the controller's revision is not pushed to, so two dirty builds of one commit cannot replace each other. There is no `--force`.
- *Operator absent.* If the controller disappears after the box accepted, the box restores its previous service after two minutes. An update is kept only once a controller has seen it working.
