# Terminal design guidelines

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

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
| Launch | Distinguish a running instance from SSH reachability and cloud-init completion. A printed DNS name proves neither readiness condition. |
| Inspect | Keep the column order stable. Zero resources yield zero rows. JSON retains an empty items array. |
| Automate | Reserve stdout for results and generated scripts. Route diagnostics to stderr. A JSON result must parse as one document. |
| Confirm | Include verb and exact target before the default-negative prompt. Flush before reading. Only an explicit affirmative or the documented bypass authorizes the command. |
| Recover | Identify the failed operation and available handle. Keep private key contents and credentials out of diagnostics. |
| Attach | Separate printing the SSH command from handing control to SSH. Respect the operator's tmux and terminal settings. |

A narrow terminal may wrap a long endpoint. Preserve the original characters for copying.
Avoid alignment that depends on a fixed tab stop. Keep prompts usable without a pointer or color.
Kleya owns the transcript until process replacement. The remote shell and tmux own subsequent interaction.

## Implementation evidence

The text list, missing-value marker, connect hint and confirmation wording appear in dispatch.
Both list commands construct [JsonList](../crates/kleya-core/src/json_envelope.rs).
The logger uses the formatter's default writer. A missing config file produced an error on stdout
in the local debug binary. A diagnostic can therefore share a stream with a result.
Top-level help lists the commands but only completions has a description among the application commands.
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

- How should the logger separate diagnostics from payloads while preserving the dry-run plan?
- Which help descriptions should fill the gaps in the command tree?
- Which terminal and screen-reader combinations form the acceptance baseline? Narrow-window and assistive technology checks remain untested.
