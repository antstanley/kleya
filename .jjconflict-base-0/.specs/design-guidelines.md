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
| Launch | Distinguish a running Node from `kleya/core/1` enrollment and `kleya-noded` readiness. A provider `running` state alone proves neither readiness condition. Say what a wait of more than a few seconds is for when it begins, when the reason changes, and at least once a minute. |
| Inspect | Keep the column order stable. Zero resources yield zero rows. JSON retains an empty items array. |
| Propose a command | A command that a message proposes for this host begins with the `--config`, `--profile` and `--region` of the caller, so that it sees the same (`Kleya` in `caller.rs`). One for another machine or on a Node has none of them. |
| Automate | Reserve stdout for results and generated scripts. Route diagnostics to stderr. A JSON result must parse as one document. |
| Confirm | Include verb and exact target before the default-negative prompt. Flush before reading. Only an explicit affirmative or the documented bypass authorizes the command. A question asked after the command has begun to act states its time limit and lapses to no. |
| Recover | Identify the failed operation and available handle. Keep private key contents and credentials out of diagnostics. |
| Attach | Separate non-attaching launch summaries and enrollment hints from interactive PTY sessions (`kleya connect`, `kleya node harness --pty`). Respect the operator's terminal settings and restore raw terminal mode on every exit path. |

A narrow terminal may wrap a long endpoint. Preserve the original characters for copying, except the ones listed in [Text from other hosts](#text-from-other-hosts).
Avoid alignment that depends on a fixed tab stop. Keep prompts usable without a pointer or color.
Kleya owns the transcript until interactive PTY handoff or child execution; the remote shell or harness owns foreground terminal bytes during an active session.

## Text from other hosts

`kleya` prints names, reasons, references and paths that it did not write. Each one is made safe where it is printed. A check made by the sender is not relied on.

| Characters | Shown as | Reason |
|---|---|---|
| Line feed, carriage return, tab | `\n`, `\r`, `\t` | A value cannot start a new line or add a column |
| Other control characters: U+0000 to U+001F, U+007F, U+0080 to U+009F | `\u001b` form, four lowercase hexadecimal digits | They start terminal sequences, move the cursor or delete text |
| Line and paragraph separators, bidirectional embeddings, overrides and isolates: U+2028 to U+202E, U+2066 to U+2069 | Same form | They break lines or change the order in which other text is read |
| Everything else, including accents, right-to-left scripts, joiners, direction marks (U+061C, U+200E, U+200F), emoji and the backslash | Unchanged | It is normal text |

- The rule applies to the whole line, not to selected values. A line that Kleya prints contains no control character except its final line feed and, in lists, the tabs between columns.
- Help and usage errors are escaped too, but keep their line feeds. A usage error quotes only what the operator's own shell passed to `kleya`.
- Text output is for reading. A literal `\n` in a name and an escaped line feed look the same. A program that needs exact values uses `--json`.
- In `--json` output and JSON logs the same characters appear as JSON `\u` escapes, so a parser returns the original string.
- Bytes that are not valid UTF-8 are refused in frames and plugin replies. In local paths and the output of helper programs, each invalid sequence is shown as U+FFFD.
- Four outputs are not escaped. Process streams (`connect`, `node exec`, `node harness`, the steps of `node apply`, `space exec`) belong to the program that writes them. Completion scripts, `config show` and the output of `ssh-keygen` under `space sign-commit` come from the operator's own files and programs.

[`display_text.rs`](../crates/kleya-core/src/display_text.rs) holds the rule and [`output.rs`](../crates/kleya-cli/src/output.rs) applies it. Clippy refuses any other way to print, see [Code style](development-guidelines.md#code-style).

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
| Any printed value | A value containing control and bidirectional characters stays on its own line and in its own column. The same value in Hebrew, Arabic, Hindi and Japanese is readable. | Captured stdout and stderr bytes, plus a manual look in one terminal. |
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
- *Where to escape.* **At output, for the whole line.** Escaping selected values depends on someone deciding correctly each time which value is remote. Escaping the line needs no such decision, and a new command is covered when it is written.
- *Escape, not delete.* **Control characters are shown as escapes.** Deleting them hides that a host sent something unusual and can join two words into a different one.
- *One escape form.* **`\u001b`, the JSON form, in text too.** One function serves both outputs. A backslash is not doubled: that would alter ordinary text to make rare output unambiguous, and `--json` is the exact form.
- *Direction marks and right-to-left letters.* **Printed unchanged.** Hebrew, Arabic and Persian text needs them, and a mark affects its neighbours no more than a right-to-left letter does. Embeddings, overrides and isolates are different: they can reorder text that follows the value.
- *Look-alike and invisible characters.* **Printed unchanged.** They do not move the cursor or alter other text, and the joiners among them are needed for correct spelling. Identifiers that decide trust, such as host IDs, digests and plugin names, are restricted to ASCII when parsed.
- *No color in logs, help and usage errors.* **Turned off.** The log writer cannot tell the formatter's color codes from received ones. No meaning may depend on color, and redirected output stays free of color codes.

**Open questions**

- Should Unicode tag characters (U+E0000 to U+E007F) be escaped too? They are invisible to a person, but a coding agent that reads text output may read them. They cannot affect the terminal, and some flag emoji use them. They are printed unchanged for now.
- Which terminal and screen-reader combinations form the acceptance baseline? Narrow-window and assistive technology checks remain untested.
