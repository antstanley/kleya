# 08 — Testing

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

[Workspace CI](../.github/workflows/ci.yml) runs nextest. The default suite uses local fixtures.
The [manual AWS procedure](../docs/e2e-aws.md) is separate from automated CI.

## Responsibilities

Use the smallest test that observes the relevant effect. Distinguish pure domain behavior,
adapter translation, operating-system behavior and actual provider results.

## Tiers

| Tier | Subject | Evidence boundary |
|---|---|---|
| Unit | Type constructors, limits, config parsing, command logic and helpers | Local invariants and failure branches |
| Core integration | [Fake command tests](../crates/kleya-core/tests/commands_with_fakes.rs), [service launch tests](../crates/kleya-core/tests/service_launch.rs) | Template lifecycle, default launch, service launch orchestration, dry-run, key regeneration, list, termination and reused-template key selection through connect |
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
- `build_revision.rs` checks revision embedding across clean, dirty and detached checkouts.
- `daemon_descriptors.rs` verifies that `daemon serve` closes inherited descriptors above stderr before opening Tokio or endpoint sockets.
- `service_controller.rs`, `service_recovery.rs` and `wire_bench.rs` exercise loopback service pairing, file copy, pushed updates, rollback recovery, journal recovery and compressed framing throughput.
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
  implicit wait on connect and opt-out on SSH launches. [Cancellation tests](../crates/kleya-core/src/util.rs)
  interrupt the interval sleep. An in-flight TCP attempt has its own two-second budget.
  When checking manually, interrupt a retry interval and expect exit 130 with the instance ID.
  Compare `launch --ssh --connect` with `launch --ssh --connect --no-wait-bootstrap` for the two SSH probes.
  Use `--ssh` for legacy launches in template, key, forwarding and session tests.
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
- Launch without an SSH executable, key, public DNS or ingress. Verify masked daemon and socket units, no SSH listener after reboot, explicit legacy opt-in, no SSH calls, service installation, artifact verification, separate identities, correct ordering and no dry-run side effects. Retain legacy template and SSH regression suites.
- Exercise first enrollment after CLI exit, expired or replayed proofs, competing enrollments, wrong launch bindings, mismatched peers, revocation, service reboot, local restart, relay fallback, lost acknowledgement and zero automatic replays.
- Delay first contact until long after launch, then check expiry at 60 seconds from issuance. Test secret redaction, fresh challenges, transcript substitution, concurrent proofs, crash before and after commit, and reconnect with delivery disabled. Test independent fingerprint match and mismatch, no implicit downgrade, and manual launch without a key or role. Confirm the AWS adapter rejects decryption by a different instance sharing the same role and rejects missing or altered context.
- Post-quantum pairing tests exercise `ML-KEM-768` encapsulation, `ML-DSA-65` transcript signatures and `BLAKE3-XOF` key derivation across automatic secret enrollment, composite `BLAKE3` fingerprint enrollment, interrupted-commit recovery, legacy post-update `RemoteBinding` upgrade and local-daemon session parking. Negative tests confirm rejection of malformed proof key and ciphertext lengths without panicking, and confirm that a peer holding the matching `iroh` `Ed25519` secret key is rejected on reconnect if its `ML-DSA-65` key or `pairing_key` differs.
- Session store tests verify `kleya-session-v2` composite `mldsa65-ed25519` signatures and confirm independent rejection when either public-key half or either signature half is altered, when a `kleya-session-v1` tuple is signed, or when a 32-byte `Ed25519`-only key is supplied. Release client tests inspect the loopback TLS `ClientHello` to confirm TLS 1.3-only `supported_versions` and an `X25519MLKEM768` key share.
- Test machine rollback after interrupted writes, conflicts, omitted files, path escapes, persistence and job overrides. Verify first-failure behavior, input limits, cleanup and redaction. Exercise no terminal, local and remote fixture adapters, lock handoff, rejection of remote-supplied local commands and malformed responses.
- Copy binary, empty and multi-chunk files in both directions over loopback iroh, directly and through the local daemon. Compare bytes, digest and permission bits. Cover a missing, unreadable, directory and FIFO source, an existing destination with and without force including one that appears mid-copy, an unwritable destination directory, a wrong digest, a connection lost mid-copy in both directions and with and without resume, a stale partial file, a partial file held by another copy, a partial file left unread when the session is refused, cancellation while a partial file is hashed, a wrong digest and a short stream on the box, a download and a resumed download offered to a parked session that went silent and served by the next dial of the same or of a restarted service, an upload that is not repeated to a restarted one, a download lost or cancelled without a report of unknown outcome, the compression flag of a request in both directions, a stopped upload whose command is idle at the relay, a download started twice under one operation ID, an upload that begins only with its stream and only once, a download the box cuts short, the names of staged files against the update sweep, a write that fails on the box part way through an upload directly and through the local daemon, with a bound on the bytes read from the source, the reason reported and the next command working, the same refusal for a file sent whole before the box refuses it, mode bits above 0777 from either end, a peer that ends the session on the request, and reuse of the parked session after copies in both directions.
- Check lost launch responses, binding write failures, journal recovery without resubmission, subnet-scoped group checks, spot and on-demand request shapes, secret readiness without a prompt, termination confirmation, account drift, missing and conflicting transport evidence, manual recovery after failed proof, machine cwd inheritance, service dry-run output, child status outside ExitCode and adapter timeouts. Capture help, prompts, stdout and stderr under the terminal design checks.
- Check that an end offering another ALPN is refused in the handshake and that a frame without a field or with an unknown one is refused. Check that the revision announcement keeps its encoding and is told apart from a frame and from a lost connection. Check, directly and through the daemon, that the paired service announcing another revision ends the invocation within seconds with both revisions in the message even when its greeting frame cannot be read, that it is told the controller's revision, and that another dialer announcing another revision with the service's own greeting does not end the invocation. Check that an unpaired record goes by the instance and nonce in the greeting, that a session made under the override is refused to an invocation without it while it answers and gives way to the next dial once it is silent, and that a daemon refuses an invocation of another revision. Round-trip binary data through compressed pipes, reject a truncated frame, and deliver a flushed line before the stream ends. Check that a peer cannot leave more unread than the connection window by opening more streams, that a frame declaring a large window is refused, and that a line of input or output is sent before more follows. Check that the greeting names the service run, that a greeting naming none is refused, and that only `KLEYA_NO_COMPRESSION=1` or a PTY turns compression off. Check that the first start travels ahead of the readiness reply, that a box which is not ready receives no payload and runs nothing, that a silent parked session gives way to the next dial with the same operation ID, that the start is not repeated to a restarted service, that a service refuses an operation ID it has already begun on an earlier connection, that it accepts one whose controller left before sending a stream, that no program starts before its input stream arrives, and that a program which cannot start is reported as that through compressed streams.
- Drive a fixture harness with binary input, delayed output after EOF and simultaneous stderr larger than the queue. Verify exact bytes, status, resize, terminal restoration and disconnect cleanup. Exercise a real Linux Rex session surviving CLI exit, then explicitly clean it up. Test missing binaries and unsupported architectures.
- Release selection, digest parsing, download verification and every refusal run against a loopback HTTP server. No test reaches GitHub.
- The update exchange's encoding is pinned byte for byte. The box's side is tested over in-memory streams for each refusal, checking that the executable and its directory are unchanged, and the restore step is run as the unit runs it, extracted from the install script.
- Push, refusal, a service that predates updates, a restored service and a box that never returns run over real loopback connections. Probation and its end run through the production service loop.

### Acceptance checks beyond the current fixtures

The earlier designs also called for the following checks. Treat them as verification
targets when changing these paths. A green default suite does not establish all of them.

| Path | Expected observation |
|---|---|
| Configuration | Round-trip non-default valid records through TOML, YAML, JSON and commented JSONC. Compare the parsed records before applying CLI overrides. |
| Local keys | Generate a key in a temporary directory. Verify directory mode `0700` and file mode `0600`, then widen the file permissions and verify that access fails. |
| Orphan recovery | Parse `launch --ssh --regenerate-key --dry-run` and verify the flag reaches planning without deleting or importing a key. Without `--ssh` reject regeneration before provisioning. A real SSH launch against fakes must still reject mismatched fingerprints. |
| Instance lifecycle | Check that a managed-only list without a name filter includes the new ID and that a running-only list excludes it after termination. Exercise provider failures separately from unsupported emulator operations. |

## Snapshot tests (`insta`)

Stored at [crates/kleya-core/tests/snapshots/](../crates/kleya-core/tests/snapshots/):

- `render_snapshot__setup_devbox_default.snap` — full rendered SSH script with ghostty terminfo on and dev-tools off.
- `render_snapshot__setup_devbox_no_ghostty.snap` — same SSH script with `install_ghostty_terminfo = false`.
- `render_snapshot__service_default.snap` — rendered service bootstrap script with fixed public inputs and ghostty terminfo on.
- `render_snapshot__service_no_ghostty.snap` — rendered service bootstrap script with `install_ghostty_terminfo = false`.

The four snapshots cover both SSH template rendering and service bootstrap rendering across both Ghostty settings. Snapshots are reviewed with `cargo insta review`; never regenerate blindly. A snapshot diff in CI means either the template changed (intentional → review and commit the new `.snap`) or something else changed the rendering (unintentional → bug).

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
