# Change — Separate command results from diagnostics

**Status:** Merged · **Merged:** 2026-12-14 · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Target:** Repo-wide

Route tracing to stderr in both formats. Make a successful dry-run plan a command result on stdout.

## Motivation

A diagnostic can precede the JSON object from list or a generated shell script. A consumer then receives invalid input even if Kleya exits successfully.

Routing all tracing to stderr alone would also move the dry-run plan. Its visibility currently depends on the log filter.

## Affected spec pages

| Canonical page | Change |
|---|---|
| [02-cli-surface.md](../../02-cli-surface.md) | Separate process streams and replace the dry-run flag description |
| [architecture-principles.md](../../architecture-principles.md) | Set tracing writer |
| [06-launch-and-connect.md](../../06-launch-and-connect.md) | Replace the plan log event |
| [design-guidelines.md](../../design-guidelines.md) | Replace the mixed-stream observation |

## Proposed changes

### `.specs/02-cli-surface.md` → `kleya launch` (Modify)

Replace only the dry-run row.

> | `--dry-run` | Resolve the AMI and print one plan line on stdout without provisioning, independent of the log filter. |

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Replace the stream rules and retain the row formats, JSON shape and confirmation details.

> Kleya writes result payloads to stdout. Both list commands emit one JsonList document under `--json`, including on empty results. Diagnostics and confirmation prompts go to stderr. Log format affects diagnostics only.
> A successful `launch --dry-run` writes a single plan line to stdout regardless of verbosity. A failure before result generation leaves stdout empty. Output from an attached SSH process belongs to SSH.

### `.specs/architecture-principles.md` → Logging shape (Modify)

> Both text and JSON formatters write to stderr and suppress the target. The environment filter affects diagnostics only.

### `.specs/06-launch-and-connect.md` → `LaunchService::run` orchestration (Modify)

Replace the dry-run event in step 2 of the diagram and the paragraph describing the event. Retain the other steps.

> 2. Dry-run emits the plan through dispatch and returns before ensure_template.
>
> The dry-run path resolves the plan once and returns before key reconciliation or provisioning. Dispatch prints `template=<name> instance=<name> key=<name> ami=<id>` in that order with a final newline. No attach or wait follows.

### `.specs/design-guidelines.md` → Implementation evidence (Modify)

Replace only the observation beginning “The logger uses” through “with a result.” Keep the help observation unchanged.

> Both tracing formatters direct diagnostics to stderr. List documents, completion scripts and printed SSH commands remain independently consumable on stdout.

## Implementation notes

1. In `crates/kleya-cli/src/logging.rs:3`, configure both formatting layers with an explicit stderr writer.
2. Expose the existing plan builder at `crates/kleya-core/src/commands/launch.rs:94` for dry-run use. Return only the plan to the caller and keep the internal reuse flag private. Preserve the service's no-mutation behavior for direct callers. In `crates/kleya-cli/src/dispatch.rs:146`, render that plan once and return before normal launch. Update the dry-run flag row and flow diagram together.
3. Run a dedicated integration-test child process in crates/kleya-cli/tests. The child initializes logging, parses fixture arguments and calls dispatch::run_with with InMemoryCompute, InMemoryKeyStore and a fixed generator. The parent captures stdout, stderr and status separately. Keep fake selection out of the shipped binary and exclude test-runner banners from the captured streams. Exercise empty and populated results, text and JSON logging, verbose and disabled filters. Parse the entire stdout as one document for each JSON case. Check for exactly one plan and no mutations.
4. Verify a missing config file yields status 74, empty stdout and a diagnostic with logging enabled. Check completions and `connect --print` against uncontaminated fixtures. Document the stream change for scripts that previously read logs from stdout.

## Merge plan

1. After the checks above pass and the change ships, apply each block to its named section and update the page dates.
2. Remove the corresponding resolved questions and reconcile the user guide. The canonical schema stays unchanged.
3. Mark this proposal Merged, add the merge date and move it to `changes/merged/`. Adjust relative links for the extra directory.
4. Replace its pending entry in [the index](../../README.md#change-specs) with a history link and verify all links.

## Assumptions and open questions

**Assumptions**

- Consumers can capture the two file descriptors separately.

**Decisions**

- *Dry-run.* **Selected a stable field order.** Operators can inspect the plan even when diagnostic logging is disabled.

**Open questions**

- Do any distributed skill examples depend on the old tracing prefix?
