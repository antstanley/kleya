# Terminal design guidelines

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya serves an operator at a Unix terminal and programs reading the same commands through pipes.
The shared design unit is one invocation. A reader needs to identify the target, understand the result
and know whether another action is necessary.

## Authority

| Source | What it establishes |
|---|---|
| [Argument declarations](../crates/kleya-cli/src/clap_args.rs) | Help hierarchy, flag spelling, environment bindings and shell choices |
| [Dispatch](../crates/kleya-cli/src/dispatch.rs) | Result fields, confirmation, completion generation and process replacement |
| [Logging](../crates/kleya-cli/src/logging.rs) | Filtering and text or JSON diagnostics |
| [CLI surface](02-cli-surface.md) and [errors](07-error-model.md) | Current behavior and exit statuses |

The rules below consolidate terminal conventions. The evidence section distinguishes implementation from policy.

## Visual foundations and voice

- Lead with the action and identify the resource. Keep IDs intact even when a friendly name exists.
- Use literal flag and command spelling in help. State what a command does and name consequential options.
- Give a copyable next command when attachment requires a separate step. Keep explanatory text outside argv.
- Use the terminal's font, contrast and line wrapping. Convey status with words and values independent of color.
- Keep one record per line in text lists. Separate fields with tabs and use a dash for missing optional display values.
- Keep output readable as a transcript. Avoid cursor-dependent updates, animated progress and timing-dependent instructions.

## Interaction and adaptation

| Journey | Rule |
|---|---|
| Discover | Keep the command tree navigable through keyboard help and completions. Explain unfamiliar verbs in place. |
| Launch | Distinguish a running Node from `kleya/core/1` enrollment and `kleya-noded` readiness. A provider `running` state alone proves neither readiness condition. |
| Inspect | Keep the column order stable. Zero resources yield zero rows. JSON retains an empty items array. |
| Automate | Reserve stdout for results and generated scripts. Route diagnostics to stderr. A JSON result must parse as one document. |
| Confirm | Include verb and exact target before the default-negative prompt. Flush before reading. Only an explicit affirmative or the documented bypass authorizes the command. A question asked after the command has begun to act states its time limit and lapses to no. |
| Recover | Identify the failed operation and available handle. Keep private key contents and credentials out of diagnostics. |
| Attach | Separate non-attaching launch summaries and enrollment hints from interactive PTY sessions (`kleya connect`, `kleya node harness --pty`). Respect the operator's terminal settings and restore raw terminal mode on every exit path. |

A narrow terminal may wrap a long endpoint. Preserve the original characters for copying.
Avoid alignment that depends on a fixed tab stop. Keep prompts usable without a pointer or color.
Kleya owns the transcript until interactive PTY handoff or child execution; the remote shell or harness owns foreground terminal bytes during an active session.

## Implementation evidence

The text list, missing-value marker, enrollment/connect hints and confirmation wording appear in [`dispatch.rs`](../crates/kleya-cli/src/dispatch.rs), [`node.rs`](../crates/kleya-cli/src/node.rs), [`cap.rs`](../crates/kleya-cli/src/cap.rs), and [`space.rs`](../crates/kleya-cli/src/space.rs).
Structured `--json` commands construct [`JsonList`](../crates/kleya-core/src/json_envelope.rs) or [`JsonData`](../crates/kleya-core/src/json_envelope.rs) via [`envelope.rs`](../crates/kleya-cli/src/envelope.rs).
Both tracing formatters direct diagnostics to stderr. JSON envelopes and completion scripts remain independently consumable on stdout.
The clap tree provides a short purpose for every command and nested action. Consequential options state their effect before an operator invokes the command.
The generated help and missing-file check establish text behavior only.

## Design definition of done

| Changed surface | Required observation | Evidence |
|---|---|---|
| Help and completions | Keyboard users can discover the command, purpose and options. Generated script contains only shell content. | Capture help at narrow and wide widths and inspect redirected completion output. |
| Lists | Long DNS, absent name, unknown state and empty results retain their meaning. Both JSON envelopes parse with logging enabled. | Fake provider fixtures and separate process captures of stdout, stderr and status. |
| Confirmation | Screen reader announces the action and target before input. Blank, EOF and negative answers cause no mutation. | Manual terminal check plus fake call counts for refusal, affirmative and bypass. |
| Launch and attach | Success, cancellation and failure identify the correct instance. Printed argv survives copying with spaces in paths. | Compare transcripts with fake service results and inspect argv without connecting. |
| Terminal adaptation | Meaning survives wrapping, disabled color and increased font size. No essential state depends on animation. | Manual transcript and keyboard review with relevant preferences. |

Record revision, command, fixture, OS, terminal, columns, font scaling, theme, input method and assistive
technology used. Mark each check verified, failed, not tested or not applicable with a reason.
[Automated tests](08-testing.md) support individual behaviors. CI has no terminal accessibility gate.

## Assumptions and open questions

**Assumptions**

- The terminal supplies font rendering, scrolling and assistive technology integration.

**Decisions**

- *Stream ownership.* **Reserved stdout for results.** Scripts need to consume JSON and completions without filtering logs.
- *Confirmation.* **Kept the negative default.** A stray Return must leave the resource untouched.
- *Accessibility.* **Chose transcript and keyboard checks.** These exercise the local interface through both interactive and redirected input.

**Open questions**

- Which terminal and screen-reader combinations form the acceptance baseline? Narrow-window and assistive technology checks remain untested.
