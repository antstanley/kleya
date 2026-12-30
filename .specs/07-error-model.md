# 07 — Error Model

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The [core error enum](../crates/kleya-core/src/error.rs) carries typed causes through workspace services. [Main](../crates/kleya-cli/src/main.rs) records the display string on stderr and converts the error into a stable process exit code via [`exit_code::code_for`](../crates/kleya-cli/src/exit_code.rs).

## Responsibilities

- Preserve enough context to identify the failing resource, plugin, Space, or invalid input without leaking secrets.
- Keep cloud SDK and plugin wire types outside `kleya-core`.
- Give humans and coding agents a stable numeric category even when diagnostic wording changes.

## Exit-code mapping

`code_for` matches every `kleya_core::Error` variant. `ExitCode` in [canonical-types.schema.json](canonical-types.schema.json) includes successful completion (`0`).

| Status | Core variants | Interpretation |
|---|---|---|
| 0 | None | Dispatch returned successfully |
| 1 | `UserDataTooLarge` | Input or bootstrap payload exceeded a bound |
| 2 | `ConfigInvalid`, `UserDataNotUtf8`, `BootstrapRender` | Configuration, flag, document, Library, or disabled-capability validation failed, a Node refused a Library, or the name for a new Node is taken |
| 3 | `InstanceNotFound`, `NoDefaultVpc`, `NoSubnetInDefaultVpc` | Requested Node or resource absent |
| 4 | `AmbiguousHandle`, `AmbiguousNodeHandle` | Multiple Nodes matched the handle |
| 6 | `LaunchWaitTimeout`, `NodeWaitTimeout` | Node did not reach `Running` within the wait budget |
| 8 | `CloudInitFailed` | The Node is not ready, its bootstrap has failed, or it did not become ready within 900 seconds. The text has the Node's reason |
| 9 | `UnmanagedInstance`, `UnmanagedNode` | Target Node lacks required Kleya management ownership |
| 10 | `UserAborted` | Confirmation or interactive consent declined, not given in time, or needed where nobody can be asked and no [approval in advance](11-credentials-and-sso.md#approval-in-advance) covers it. The message `aborted by user` names `--yes` only if the command has that option, was called without it and was not interrupted. Also a question of `--preset`, and a request to a Node or a provider plugin, that SIGINT ended in a command that [SIGINT handling](02-cli-surface.md#sigint-handling) does not list with `130`, such as `kleya node enroll`, `kleya node update`, `kleya cap enable --node` and `kleya space creds` |
| 70 | `Adapter`, `PluginFailed` | Compute or auth provider plugin returned a provider error |
| 71 | `CapacityUnavailable` | The provider has no capacity for this size, market and place now. Nothing was started |
| 72 | `QuotaExceeded` | A quota of the account is reached. Nothing was started, and repeating does not help |
| 74 | `Io`, `RevisionMismatch` | Local I/O, a Node that does not answer, a session with a Node that [ends without a result](nodes/specs/03-process-io-and-terminals.md#pipe-and-pty-rules), IPC version mismatch, unreachable `kleyad.sock`, plugin spawn/protocol failure, a `kleyad`, `kleya-noded` or `kleya-spaced` revision mismatch, or a pushed binary that the Node refused, rolled back or never confirmed. Also a Node that does not take the secrets of a program, or no longer has them |
| 75 | `LeaseFenced` | Active Space workspace lease was superseded by a higher `epoch` (`412 Precondition Failed`) or exceeded `LEASE_STRICT_GRACE_SECONDS`; the supervised child was stopped. After a takeover, unflushed edits are quarantined; at the `strict` limit they stay in the local store |
| 76 | `RevokeNotAcknowledged` | The Node is revoked on this host and its sessions are closed, but it did not acknowledge the notice. What became of its access to Spaces does not change this code |
| 77 | `MemoryExhausted` | The kernel ended a process of the session on a Node for lack of memory, and the program did not end with `0`. The text has the limit that was reached and the status of the program |
| 130 | `Cancelled`, `NodeWaitCancelled` | A cancellable wait observed SIGINT. Also a session with a Node that SIGINT ended while a program ran |

Missing or disabled capability or provider binaries (`kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-<provider>`) return `ConfigInvalid` (2) with the exact `kleya cap enable <cap>` or `kleya node provider enable <provider>` remediation command, or for `kleyad`, which no command installs, the release archive to take it from.

A Space flush that cannot commit a complete snapshot (`FlushIncomplete`) and a garbage collection, or its dry run, that stops because it cannot tell what is referenced (`GcStopped`) return `Io` (74). During garbage collection this includes a record that fails its time or grant check. `space-core` maps both to `SpaceExitCode::Io`, and `kleya-spaced` reports them with the IPC and worker error code `io`. Neither discards local data. Diagnostics name the workspace path or the object key and never include record contents.

`RevisionMismatch` (74) also stands for a [`kleya-spaced` of another build](spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping) that could not decode a request, or whose answer `kleya` could not decode. A command that is refused because `kleya` or `kleya-spaced` is outdated for a Space returns `ConfigInvalid` (2), because an update helps and a repetition does not.

Updating binaries uses the existing categories. An installed binary that the target release does not contain or that is not trusted, a download that fails verification, a new binary that does not report the target version, and a replacement that stopped part way return `Io` (74). Asking Kleya to install or update a binary it does not publish, and `kleya cap update --node` or `kleya node update` without a suitable local binary, return `ConfigInvalid` (2). An interrupt of `kleya update` before the first replacement, or of `kleya node update` while it waits for the Node, returns `UserAborted` (10). No failure is reported with status 0.

`kleya space verify-commit` exits `1` if the commit [is not verified](spaces/specs/02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj). This is a result, which stdout has with its reason, and no error of the command.

`kleya status` exits `1` if something needs attention, also if it could not ask everything, and `74` if it found no problem but could not ask a Node or a part of its state. Neither is an error of the command: the result is on stdout in both cases.

`kleya node provider setup` and `teardown` use the existing categories. A plan or step with a conflict, an account that differs from the pinned one, `--yes` without a pinned account, no terminal without `--yes`, and a teardown while Nodes, or instances of others with their role, remain return `ConfigInvalid` (2). Declining the question returns `UserAborted` (10). A step that the provider refuses returns `PluginFailed` (70), also if earlier steps succeeded. A step that is still `pending` at the end of its limit returns `NodeWaitTimeout` (6). SIGINT returns `NodeWaitCancelled` (130). `0` means that everything in the plan is in place, or for `--dry-run` that a plan without conflicts could be made.

Clap handles invalid syntax before dispatch and exits 2. Foreground `kleya node exec`, `kleya node harness`, `kleya connect`, `kleya library run`, and `kleya space exec` pass through child exit status (or `128 + signal`) separately from `ExitCode`. The exception is `77`, which `kleya node exec`, `kleya node harness` and `kleya node apply` return in place of a status other than `0` and `75`. Invalid source configuration, unsupported platform, missing authorization, expired grants, and identity mismatches return `ConfigInvalid` (2); refused or unavailable interactive consent returns `UserAborted` (10); helper launch, timeout, store transport, verification, and `kleyad` / `kleya-spaced` IPC I/O failures return `Io` (74). A stored Space record that fails its time or grant check, and a workspace lease that is missing or does not pass this host's mark, return `ConfigInvalid` (2); the message names `kleya space recover`. During `kleya space gc` the same failures stop the collection with `Io` (74). An object store that reports no usable time returns `Io` (74). `kleya space recover` exits `1` when failing records remain or, with `--ws`, when no complete snapshot of the workspace is left, as `kleya space verify-commit` does for a commit that does not verify. The exits of `kleya space recover --lost-record` are listed under [Replacing a lost access record](spaces/specs/06-ipc-and-daemon.md#replacing-a-lost-access-record). A revoked Space grant (`GrantRevoked`), an access record that is older than the host's grant or conflicts with one already accepted (`AccessRecordRejected`), and a host that has not received the current keys (`KeysNotDelivered`) return `ConfigInvalid` (2). The message for the last names the `kleya space mount` or `kleya space attach` command that delivers them. `kleya space init` returns the same code, with nothing changed, if this host already has a Space of that name that is complete or cannot be finished, if the prefix in the bucket is in use, or if there is no `kleya-spaced` that can be used. If another host takes the prefix while `init` runs, it returns the same code and keeps the new configuration and root key. It returns `Io` (74) if it cannot tell what is in the prefix, or whether the manifest was stored. Attaching a Space of which nothing is in the bucket or on the host returns `ConfigInvalid` (2). A saved access record that is damaged, too large or of another Space returns the same code and names the file. `kleya space revoke` and `kleya space rotate-keys` return `ConfigInvalid` (2) with nothing changed when a live member could not get the new keys, and exit `1` when the change is in force and a listed step remains. `kleya node revoke` keeps `74` or `76` of the Node's own revocation whatever becomes of its Spaces. If that revocation is complete, the command exits `1` when the operator agreed to end the Node's access to Spaces and a Space could not be checked, was not revoked, may not have been, or has a step left. An offer that is declined, not answered in time or interrupted is not an error. Every other Space command that uses the root key returns `ConfigInvalid` (2) while access records are in conflict, and its message names `kleya space rotate-keys`. `kleya space members` exits `1` when it could not read a record that may belong to a live member. Diagnostics omit raw tool output, store contents, private locators, and credential values.

A `kleya-spaced worker` that a signal ends returns `Io` (74). The message names the signal, and after `SIGKILL` on macOS also how to replace the file, because macOS can end a program that was copied over an older one.

A Space mount or unmount command that fails, times out or finds the mountpoint busy returns `Io` (74). A `kleya-spaced` that cannot start returns `ConfigInvalid` (2) if it has ended with that code itself, and otherwise `Io` (74), in both cases [with its own reason](spaces/specs/06-ipc-and-daemon.md#daemon-lifecycle-and-unmounted-worker-mode). `kleya space mount` on a machine that [can never mount](spaces/specs/08-local-copy.md#when-a-copy-is-used) returns `ConfigInvalid` (2) before anything is signed. A [local copy](spaces/specs/08-local-copy.md) that could not be made, from which a file with content could not be stored, or whose last files were kept at its end, returns `Io` (74) and says why. Unmounting a suspended Space or a retained local store that may hold unflushed edits, or using such a Space before it is re-attached, returns `ConfigInvalid` (2) with the `kleya space mount <name>` remediation command. So does a local store that cannot be used, for example because it is damaged or belongs to another Space; the message names its path. The same holds if the store is not where the configuration says, if its place is missing, if there are two stores, if a place is not suitable, and if `kleya space store move` finds the Space mounted or copied. A move that fails while it copies, compares or records returns `Io` (74). `kleya space unmount --discard` returns `UserAborted` (10) without consent and `InstanceNotFound` (3) if there is nothing to delete. An unmount whose flush or release fails returns that failure, for example `Io` (74) or `LeaseFenced` (75), and says that the Space is no longer mounted but still holds its local data. `kleya terminate` returns `UserAborted` (10) when edits on the Node may not be stored and nobody accepted their loss in time.

A frame or plugin reply that is too large, is not the expected JSON, or fails validation when `kleya` receives it returns `Io` (74). This covers `kleya-node-<provider>`, `kleya-auth-<name>` and the program named by `KLEYA_SESSION_PROVIDER`. The message names the sender and does not quote the contents. The operator's input was not at fault, so `ConfigInvalid` (2) does not apply. A well-formed session reply that `kleya` does not accept is a refused authorization and stays `ConfigInvalid` (2): the identity is malformed, unverified or changed, or the grant has expired or holds a variable or value that the preset does not allow. A result, prompt, help text or usage error that cannot be written also returns `Io` (74).

## Adapter boundary

Out-of-process `node-provider/v1` plugins return structured `NodeProviderResponse::Error { code, message }` frames translated into `Error::PluginFailed` (`70`) or matching typed domain errors (`InstanceNotFound` / `3`, `ConfigInvalid` / `2`, also for `conflict`, `NodeWaitTimeout` / `6`, `UnmanagedNode` / `9`, `CapacityUnavailable` / `71`, `QuotaExceeded` / `72`, `NodeWaitCancelled` / `130`). `kleya-auth-aws` maps AWS SSO/STS failures into `Error::Adapter` (`70`) or `ConfigInvalid` (`2`) without exposing AWS SDK types in `kleya-core`.

## Logging the error

The logging call records `error = %e` on stderr. The error may quote a Node, plugin or daemon, so `Error` values hold the text as received and the log writer escapes it (see [Text from other hosts](design-guidelines.md#text-from-other-hosts)). The schema's `Error` definition is a documentation projection using a variant discriminator and fields. See [terminal design](design-guidelines.md) for stream rules and verification.

## Assumptions and open questions

**Assumptions**

- Callers inspect process status independently of log filtering.

**Decisions**

- *Classification.* **Group related causes under stable numeric exit codes and remove retired SSH-only codes (`5`, `7`).** Scripts and coding agents rely on stable categories without parsing error text.
- *Received text in errors.* **`Error` and the received types keep the original text.** `--json` and later processing need the real value, and escaping twice would garble it.
- *Session provider replies.* **A broken reply is 74, a refused grant is 2.** A plugin that does not follow the protocol needs repair. A refused grant needs another sign-in or configuration.
- *Separate codes for capacity and quota.* **`71` and `72`, not `70`.** A script can try another size, market or region after the first, and must not after the second.
- *Dedicated exit code `75` (`LeaseFenced`).* **Distinguish Space workspace epoch fencing from generic I/O failures.** Lets agent supervisors detect split-brain takeover and inspect `ws/.quarantine/` or `kleya space quarantine list` cleanly.
- *Dedicated exit code `76` (`RevokeNotAcknowledged`).* **Distinguish a revocation the Node does not know about from one that may not have happened.** See [Node revocation](cli/specs/01-command-tree.md#node-revocation).
- *Dedicated exit code `77` (`MemoryExhausted`).* **Distinguish a lack of memory from a program that failed by itself.** Repeating the same command does not help, while fewer parallel jobs or a larger Node does. The status `137` alone does not show it: any `SIGKILL` gives that, and a build tool that loses a compiler exits with a status of its own.
- *`1` for Spaces left after `kleya node revoke`.* **Reuse the code that `kleya space revoke` has for a change with steps left.** The Node's own result comes first, so a script that knows `74` and `76` needs no change, and `0` after consent leaves no Space in which the Node was found and still has access.

**Open questions**

- (None at this stage.)
