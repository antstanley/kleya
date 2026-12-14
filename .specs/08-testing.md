# 08 — Testing

**Status:** Draft · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Scope:** Repo-wide

[Workspace CI](../.github/workflows/ci.yml) runs nextest. The default suite uses local fixtures.
The [manual AWS procedure](../docs/e2e-aws.md) is separate from automated CI.

## Responsibilities

Use the smallest test that observes the relevant effect. Distinguish pure domain behavior,
adapter translation, operating-system behavior and actual provider results.

## Tiers

| Tier | Subject | Evidence boundary |
|---|---|---|
| Unit | Type constructors, limits, config parsing, command logic and helpers | Local invariants and failure branches |
| Core integration | [Fake command tests](../crates/kleya-core/tests/commands_with_fakes.rs) | Template lifecycle, default launch, dry-run, key regeneration, list, termination and reused-template key selection through connect |
| CLI integration | [CLI tests](../crates/kleya-cli/tests/) | Argument parsing, fake dispatch, temporary files and format fixtures |
| AWS emulator | [Floci](../crates/kleya-aws/tests/floci/) | Ignored template and instance lifecycle cases |
| Live AWS | [Manual checks](../docs/e2e-aws.md) | Operator-controlled resource lifecycle |

## Per-crate test conventions

The core command integration target requires `test-support`. Select it explicitly for isolated
core runs. The CLI dev dependency enables the feature for workspace testing.
The fake compute and key store exercise service behavior without AWS credentials.

### CLI fixtures

- `cli_smoke.rs` dispatches an empty list against fakes and parses the completions command.
- `config_roundtrip.rs` serializes and parses defaults in TOML, YAML and JSON.
  A separate JSONC sample includes a comment.
- `key_store_fs.rs` covers key generation, reading, absent paths and deterministic fingerprint formatting.

These tests do not establish that stdout from a real binary contains only the requested result.
See [design acceptance](design-guidelines.md#design-definition-of-done) for transcript checks.

### Floci

The separate job starts Floci and selects ignored tests with `--run-ignored all`.
It sets the emulator endpoint and test credentials. The workflow marks the job
`continue-on-error` because of launch-template support limitations.
A successful overall workflow does not prove these tests passed.

## Snapshot tests (`insta`)

Stored at [crates/kleya-core/tests/snapshots/](../crates/kleya-core/tests/snapshots/):

- `render_snapshot__setup_devbox_default.snap` — full rendered script with ghostty terminfo on and dev-tools off (the production launch path's default).
- `render_snapshot__setup_devbox_no_ghostty.snap` — same script with `install_ghostty_terminfo = false`.

Snapshots are reviewed with `cargo insta review`; never regenerate blindly. A snapshot diff in CI means either the template changed (intentional → review and commit the new `.snap`) or something else changed the rendering (unintentional → bug).

---

## Coverage

`cargo llvm-cov --workspace --fail-under-lines 50` runs in CI. The 50 % line floor is a guardrail, not a target — agent contributors are expected to add tests for the code they write, not pad against the floor. No adapter-specific exclusion appears in the workflow command.

---

## CI matrix

[.github/workflows/ci.yml](../.github/workflows/ci.yml):

| Job | Steps | Blocking? |
|---|---|---|
| `test` | `fmt --check`, `clippy -D warnings`, `nextest run --workspace`, `deny check`, `llvm-cov --fail-under-lines 50` | Yes |
| `floci` | Wait for Floci health, run `cargo nextest run -p kleya-aws --run-ignored all` against `localhost:4566` | **No** (`continue-on-error: true`) |
| `skill-package` | Package the `using-kleya` skill, verify the `.skill` archive, smoke-test `install-skill.sh` against a fake `$HOME` | Yes |

Workflow files reference version tags. The separate [Actions lockfile](../.github/workflows/actions.lock) records commit IDs for those references. The workflow text alone does not establish lockfile enforcement.

---

## Local checks

[Development guidelines](development-guidelines.md#definition-of-done) list hook and CI commands.
[CONTRIBUTING](../CONTRIBUTING.md) covers isolated test and emulator setup.

## Assumptions and open questions

**Assumptions**

- Emulator runs need Docker and an available endpoint.

**Decisions**

- *Separation.* **Kept emulator results separate.** Partial API support limits the conclusions a green build supports.
- *Snapshots.* **Kept both Ghostty settings.** The two scripts exercise conditional rendering.

**Open questions**

- What emulator evidence would justify making the lifecycle job blocking?
