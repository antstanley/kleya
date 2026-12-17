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

- [help.rs](../crates/kleya-cli/tests/help.rs) walks the command tree, checks help before setup and verifies environment values remain hidden.
- `streams.rs` captures dispatch output with fake adapters and checks missing-config failure in the shipped binary.
See [design acceptance](design-guidelines.md#design-definition-of-done) for transcript checks.

### Floci

The separate job starts Floci and selects ignored tests with `--run-ignored all`.
It sets the emulator endpoint and test credentials. The workflow marks the job
`continue-on-error` to keep emulator checks advisory.
A successful overall workflow does not prove these tests passed.

## Regression coverage

Exercise bindings and duplicate keys in all four formats. The [provider fixtures](../crates/kleya-cli/src/session/fixtures.rs) isolate local tools and check mixed issuance, wrong identities, malformed or expired grants, profile isolation, Git approvals and issuer signatures. Both dispatch paths carry all nine source choices to the consent boundary. The [store tests](../crates/kleya-cli/src/session/stores.rs) cover lookup errors, duplicate entries, cancellation and bridge signature rejection. Run the ignored native macOS test only with an unlocked test keychain. Windows CI invokes the [disposable entry test](../tools/windows-session/test.ps1) through WSL, including wrong-user and wrong-preset checks. The Rust suite verifies the detached signature independently.

- [Dispatch fixtures](../crates/kleya-cli/src/dispatch.rs) cover profile precedence and both clients offline, session selection on both attachment routes and invalid explicit options before setup.
- [Attachment tests](../crates/kleya-cli/src/attachment.rs) cover option merging and ordered transfers that stop on failure. [Session tests](../crates/kleya-cli/src/session.rs) cover refusal, missing capability, replacement, opt-out, invalid grants and cleanup after failed sync.
- [Render tests](../crates/kleya-core/tests/render_snapshot.rs) check opt-in session support and dependency order independently of the two script snapshots.

- [Dispatch tests](../crates/kleya-cli/src/dispatch.rs) cover the default, explicit wait,
  implicit wait on connect and opt-out. [Cancellation tests](../crates/kleya-core/src/util.rs)
  interrupt the interval sleep. An in-flight TCP attempt has its own two-second budget.
  When checking manually, interrupt a retry interval and expect exit 130 with the instance ID.
  Compare `launch --connect` with `launch --connect --no-wait-bootstrap` on a slow bootstrap.
  Both paths still probe SSH.
- [Core fakes](../crates/kleya-core/tests/commands_with_fakes.rs) cover a cloud-only key
  with and without regeneration. The adapter-level acceptance check is to register a
  public key, delete it, register a different key under the same name and compare
  fingerprints. The current Floci suite has no dedicated keypair round-trip test.
- The [Floci harness](../crates/kleya-aws/tests/floci/mod.rs) checks for the presence of `KLEYA_TEST_FLOCI`.
  Set it to `1` and supply `KLEYA_TEST_FLOCI_ENDPOINT` for an existing emulator.
  Otherwise the harness starts a digest-pinned Docker image once per test process.
  [Instance tests](../crates/kleya-aws/tests/floci/instance_lifecycle.rs) check the name
  and managed listing before termination. Key setup, template creation and launch must succeed when the emulator is enabled. Both lifecycle tests use the production gzip encoder.
  For an unknown ID the test accepts an error or absence from a subsequent list.
  It does not check disappearance of the launched instance after termination.
- [Oversized bootstrap input](05-bootstrap-rendering.md) exercises rendering and encoding
  together. Snapshot comparisons alone cannot detect a missing size check.

### Acceptance checks beyond the current fixtures

The earlier designs also called for the following checks. Treat them as verification
targets when changing these paths. A green default suite does not establish all of them.

| Path | Expected observation |
|---|---|
| Configuration | Round-trip non-default valid records through TOML, YAML, JSON and commented JSONC. Compare the parsed records before applying CLI overrides. |
| Local keys | Generate a key in a temporary directory. Verify directory mode `0700` and file mode `0600`, then widen the file permissions and verify that access fails. |
| Orphan recovery | Parse `launch --regenerate-key --dry-run` and verify the flag reaches planning without deleting or importing a key. A real launch against fakes must still reject mismatched fingerprints. |
| Instance lifecycle | Check that a managed-only list without a name filter includes the new ID and that a running-only list excludes it after termination. Exercise provider failures separately from unsupported emulator operations. |

## Snapshot tests (`insta`)

Stored at [crates/kleya-core/tests/snapshots/](../crates/kleya-core/tests/snapshots/):

- `render_snapshot__setup_devbox_default.snap` — full rendered script with ghostty terminfo on and dev-tools off (the production launch path's default).
- `render_snapshot__setup_devbox_no_ghostty.snap` — same script with `install_ghostty_terminfo = false`.

Snapshots are reviewed with `cargo insta review`; never regenerate blindly. A snapshot diff in CI means either the template changed (intentional → review and commit the new `.snap`) or something else changed the rendering (unintentional → bug).

---

## Coverage

`cargo llvm-cov nextest --workspace --fail-under-lines 50` runs in CI. It is the one run of the suite there: nextest runs the tests and llvm-cov measures them. The 50 % line floor is a guardrail, not a target — agent contributors are expected to add tests for the code they write, not pad against the floor. No adapter-specific exclusion appears in the workflow command.

---

## CI matrix

[ci.yml](../.github/workflows/ci.yml) has `test` and `floci`, [skill-package.yml](../.github/workflows/skill-package.yml) has `skill-package`, and [windows-session.yml](../.github/workflows/windows-session.yml) has `windows-session`. Each workflow runs on a push to `main` or a pull request only when a path it depends on changed, so a documentation-only change runs none. `ci.yml` runs unless every changed file is documentation, the skill, a script or another workflow.

| Job | Steps | Blocking? |
|---|---|---|
| `test` | `fmt --check`, `clippy -D warnings`, `llvm-cov nextest --workspace --fail-under-lines 50`, `deny check` | Yes |
| `floci` | Wait for Floci health, run `cargo nextest run -p kleya-aws --run-ignored all` against `localhost:4566` | **No** (`continue-on-error: true`) |
| `windows-session` | Exercise the signed bridge via WSL and publish its archive | Yes |
| `skill-package` | Package the `using-kleya` skill, verify the `.skill` archive, smoke-test `install-skill.sh` against a fake `$HOME`, check that a release's installer fetches the skill from its own release and that `release-skill.yml` asks for no write permission | Yes |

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
