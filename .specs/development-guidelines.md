# Development guidelines

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Rust contributions follow Tiger Style. These rules apply across the four workspace crates.
[Architecture](architecture-principles.md) defines ownership. [Testing](08-testing.md) records actual coverage mechanisms.

## Toolchain

| Tool | Role |
|---|---|
| [Rust 1.100.1](../rust-toolchain.toml), edition 2021 | Pinned compiler, rustfmt, Clippy and rust-src |
| [Cargo workspace](../Cargo.toml) | Dependency catalog, lockfile and shared lint settings |
| cargo-nextest and insta | Test execution and bootstrap snapshots |
| cargo-deny and cargo-llvm-cov | Dependency policy and line coverage |
| Docker and Floci | Optional AWS emulator tests |
| jj and [Lefthook](../lefthook.yml) | Preferred version control and configured pre-push checks |
| cargo-dist | Release workflow described in [CONTRIBUTING](../CONTRIBUTING.md) |

## Tiger Style

Prioritize safety, then performance, then developer experience.
Make effects visible in execution order. A reviewer should see which call creates a key,
which call creates an instance and which failures can leave a resource running.
Keep resource use bounded and failure paths explicit. Prefer simple iteration to recursion.

## Defensive coding

### Where to validate

Validate file contents, CLI values, provider responses and stored key material at entry.
Use typed values across service boundaries. Check required response fields even on successful SDK calls.
Treat duplicate-resource replies according to the [provider contract](04-provider-port.md).

### Assertions in Rust

Use at least two meaningful assertions per non-trivial function under the contributor policy.
Pair a precondition with a postcondition where possible. Separate independent invariants.
Use compile-time assertions for relationships between constant bounds.
Use debug assertions only for redundant checks. Invalid user input must remain recoverable in release builds.

### Errors are data

Propagate typed results with `?`. Map provider failures at the adapter boundary.
Keep the underlying cause when wrapping a failure. Give each new domain error an explicit
[exit mapping](07-error-model.md) and a test. Never panic to handle a missing file or remote failure.

### Make invalid states unrepresentable

Use validated newtypes for identifiers and enums for closed choices.
Keep raw serde strings in the configuration boundary. Reuse the parsed view in commands.
Use optional values for genuine absence and distinguish absence from an unsuccessful lookup.

## Limits and bounds

Declare bounds in [limits.rs](../crates/kleya-core/src/limits.rs) with units in their names.
Show where each bound takes effect. A constant alone does not constrain an SDK call.
Bound waits and attempts, preserve cancellation and test immediately below, at and above each threshold.
Document concrete values alongside the affected contract.

## Version control

Prefer jj in the colocated checkout. Inspect `jj status` and `jj diff` before changing the working copy.
Keep each change independently testable. Describe the reason with `jj describe` using the
[contributor conventions](../CONTRIBUTING.md). Start separate work with `jj new`.
Resolve conflicts in jj. Inspect the target revision before moving a bookmark or using `jj git push`.
Obtain explicit permission for destructive history changes. Preserve unrelated work.

## Rust conventions

### Formatting and linting

Run rustfmt and workspace Clippy. Review the 70-line function and 100-column limits manually.
Document narrow lint allowances at their point of use. Test allowances in [clippy.toml](../clippy.toml)
do not extend to production paths.

### Code style

Keep argument parsing and presentation in the CLI, orchestration in core and SDK calls in adapters.
Borrow large inputs. Use fixed-width domain counters and reserve usize for memory lengths and indices.
Avoid production unwrap, expect, panic, todo, unimplemented and dbg calls.
Explain any exception, including a statically checked regular expression.
Keep unsafe operations out of domain code.

### Naming

Use UpperCamelCase for types, snake_case for functions and modules, and SCREAMING_SNAKE_CASE for constants.
Distinguish a name from a provider ID. End durations and sizes with units.
Keep public flag spelling consistent with [terminal guidance](design-guidelines.md).

### Testing

Pair successful paths with failures. Exercise parsers locally, commands with fakes and filesystem
behavior in temporary directories. Review literal snapshot changes before accepting them.
Keep tests deterministic and avoid dependence on the operator's AWS account.

### Documentation

Explain invariants, side effects and errors on public APIs. Update contracts, examples and
[schema definitions](canonical-types.schema.json) together when an observable type changes.

## Repository hygiene

Keep Cargo.lock aligned with dependency changes. Exclude credentials, private keys, build artifacts
and local config. Never log secrets or full SSH argument lists. Explicit `connect --print`
output is a user-requested result and can contain local paths and operator-supplied arguments.

Keep every specification under [`.specs/`](README.md). Put proposals in [changes/](changes/).
When a proposal lands, fold the outcome into the relevant pages. For withdrawals, record
the decision on the owning page. Guides and plans under `docs/` link back here.
Review generated workflow and action lock changes together.

## Guidelines for AI agents

Read the overview and affected contracts first. Follow the repo's jj preference.
Use fakes for destructive paths. Do not provision real resources or publish releases as routine verification.
Report exact checks run, gaps and residual state. Never suppress a failing check to finish a task.

## Definition of done

- Review the diff for scope, invariants, bounds, errors and changes to public behavior.
- The configured pre-push checks are `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings` and
  `cargo nextest run --workspace --no-fail-fast`.
- [CI](../.github/workflows/ci.yml) runs workspace tests, formatting and Clippy,
  `cargo deny check` and `cargo llvm-cov nextest --workspace --fail-under-lines 50`.
  Skill packaging and the Windows session bridge have workflows of their own, run when their inputs change. Floci is non-blocking.
- Review affected terminal journeys and document any verification gaps. For documentation changes,
  resolve links and check schema references against the implementation.

## Assumptions and open questions

**Assumptions**

- Local hook execution depends on installation and the push path. The repository file defines the commands.

**Decisions**

- *Style.* **Retained Tiger Style.** Resource creation and partial failure require explicit control flow.
- *Scope.* **Kept Rust as the language standard and jj as the preferred workflow.** This matches the workspace and contributor direction.
- *Enforcement.* **Separated review from automation.** Lefthook defines only pre-push checks.

**Open questions**

- Should automation check commit subjects, paired assertions or the 70-line convention? None has a dedicated repository gate.
