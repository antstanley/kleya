# 07 — Error Model

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

The [core error enum](../crates/kleya-core/src/error.rs) carries typed causes through the services.
[Main](../crates/kleya-cli/src/main.rs) records the display string and converts the error into a process status.

## Responsibilities

- Preserve enough information to identify the failing resource or invalid input.
- Keep SDK types in the adapter.
- Give scripts a stable numeric category even when wording changes.

## Exit-code mapping

Invalid source configuration, unsupported platform, missing authorization, expired grants and identity mismatches return ConfigInvalid (2). Refused or unavailable interactive consent, including cancellation of a native consent dialog, returns UserAborted (10). Helper launch, timeout, store transport and cleanup I/O failures return Io (74). Diagnostics name the preset, provider and corrective action. They omit raw tool output, store contents, private locators and credential values.

Invalid selection and unsupported delivery use ConfigInvalid (2). Refused or unavailable consent returns UserAborted (10). Credential preparation or cleanup I/O failures use Io (74) with redacted context. No failed setup proceeds to interactive attachment.

Malformed or conflicting forwarding plans return ConfigInvalid (2). Missing transfer tools and unsuccessful pre-attach transfers return Io (74), identify the failed entry and prevent attachment. SSH owns failure status after process replacement.

[code_for](../crates/kleya-cli/src/exit_code.rs) matches every variant. ExitCode in the
[schema](canonical-types.schema.json) includes successful completion.

| Status | Core variants | Interpretation |
|---|---|---|
| 0 | None | Dispatch returned successfully |
| 1 | UserDataTooLarge | Input or encoded payload exceeded a bound |
| 2 | ConfigInvalid, UserDataNotUtf8, BootstrapRender, InvalidTmuxSession, UnknownAmiAlias | Configuration, rendering or validation failed |
| 3 | InstanceNotFound, TemplateNotFound, TemplateNotFoundById, NoDefaultVpc, NoSubnetInDefaultVpc | Required resource absent |
| 4 | AmbiguousHandle | Multiple IDs matched the name |
| 5 | SshNotReady | TCP probe exhausted its budget |
| 6 | LaunchWaitTimeout | Instance did not reach Running within the wait budget |
| 7 | KeyMismatch, KeyOrphaned, KeyFileMode, UnsupportedKeyAlgorithm | Local or cloud key problem |
| 8 | CloudInitFailed | Bootstrap SSH command failed or exceeded its 900-second budget |
| 9 | NoPublicDns, UnmanagedInstance | Missing endpoint, ineligible key fallback or unmanaged target for a selected preset |
| 10 | UserAborted | Confirmation declined |
| 70 | Adapter | Provider failure |
| 74 | Io | Local I/O or failed process replacement |
| 130 | Cancelled | A cancellable wait observed the token |

Clap handles invalid syntax before dispatch and can also return 2.
After a successful Unix exec the SSH process owns the eventual exit code.
Cancellation leaves resources in place. A wait error does not establish that launch failed to create a box.

Preserve provisioning and legacy SSH codes. Map invalid options or input documents, unknown or conflicting transport evidence, missing required TTY or absent terminal selection to `ConfigInvalid` (2), unmanaged service targets to `UnmanagedInstance` (9), failed bootstrap or readiness timeout to `CloudInitFailed` (8), cancellation to `Cancelled` (130) and provider errors to `Adapter` (70). Missing trust, pairing rejection, busy controller, transport, staging, adapter execution and spawn failures use `Io` (74). An explicit rejection takes precedence over timeout. Expiry of the overall readiness wait uses 8, while standalone enrollment or revocation timeout, unknown operation outcome and terminal adapter timeout use 74.

For copy, a missing, unreadable or non-regular source, a missing or unwritable destination directory, a partial file held by another copy, a failed verification, a lost connection and a box or local daemon that predates file copy use `Io` (74). An existing destination without `--force` and a malformed pair of paths use `ConfigInvalid` (2).

`kleya update` without `--yes` and without a terminal is `ConfigInvalid` (2). Declining or cancelling `kleya update` (or cancelling a service launch before `ServiceLaunch` submission) is `UserAborted` (10). Every failed download, verification, replacement or push is `Io` (74).

Apply and launch job failures use `Io` (74) with step and child status when available. Foreground exec, harness and service shells (including launch attachment) pass through child exit status or 128 plus signal number. Omit argv, environment, files and pairing material from diagnostics.

## Adapter boundary

[AwsError](../crates/kleya-aws/src/error.rs) distinguishes SDK failures, missing response fields,
missing SSM values and violated postconditions. Its conversion wraps the cause as
`Error::Adapter` with provider `aws-ec2`. The adapter also returns domain errors directly,
including missing VPC and subnet. These follow the category table above.

## Logging the error

The logging call records `error = %e`. The schema's Error definition is a documentation projection
using a variant discriminator and fields. It describes neither a serialized Rust enum nor the full tracing event.
The JSON log formatter still receives the formatted error string.
See [terminal design](design-guidelines.md) for stream rules and verification.

## Assumptions and open questions

**Assumptions**

- Callers inspect process status independently of log filtering.

**Decisions**

- *Classification.* **Grouped related causes under one status.** A script can distinguish missing resources from ambiguous names without matching message text.
- *Provider errors.* **Retained boxed causes.** The core exposes failures without linking the SDK.

**Open questions**

- (None at this stage.)
