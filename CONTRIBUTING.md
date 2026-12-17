# Contributing to kleya

This guide is written for both humans and coding agents. It covers the repo layout, required tooling, coding conventions, the test/CI gate, and the release process. The canonical design specification lives in [`.specs/`](.specs/) — numbered product pages and shared guidelines plus a JSON Schema sidecar, indexed by [`.specs/README.md`](.specs/README.md). Read [`.specs/00-overview.md`](.specs/00-overview.md) before making non-trivial changes. See [design history](.specs/README.md#design-history) for earlier decisions.

## Repo layout

```
kleya/
├── Cargo.toml                      # workspace + dependency catalog
├── rust-toolchain.toml             # pinned to 1.100.1
├── clippy.toml
├── deny.toml                       # cargo-deny config (licenses + advisories)
├── lefthook.yml                    # pre-push hook: fmt + clippy + nextest
├── .config/nextest.toml            # runs the local daemon's timed tests a few at a time
├── crates/
│   ├── kleya-core/                 # domain types, ports, commands and override read
│   │   ├── src/error.rs            # one Error enum per crate (thiserror)
│   │   ├── src/limits.rs           # named constants — every magic number lives here
│   │   ├── src/model/              # InstanceId, KeyName, TemplateSpec, ...
│   │   ├── src/ports/              # trait CloudCompute, KeyStore, Clock, IdGen
│   │   ├── src/commands/           # one file per subcommand (orchestration only)
│   │   ├── src/bootstrap/          # pure render + encode for user-data
│   │   ├── src/test_support/       # InMemoryCompute, InMemoryKeyStore (feature-gated)
│   │   └── src/util.rs             # wait_or_cancel — shared async helper
│   ├── kleya-aws/                  # CloudCompute impl backed by aws-sdk-ec2
│   │   ├── src/ec2.rs
│   │   ├── src/client.rs
│   │   └── tests/floci/            # Floci-backed integration test
│   ├── kleya-cli/                  # the `kleya` binary
│   │   ├── src/main.rs             # ~30 lines: parse → SIGINT handler → dispatch
│   │   ├── src/clap_args.rs        # clap derive types only
│   │   ├── src/config_loader.rs    # multi-format loader
│   │   ├── src/dispatch.rs         # match Cmd { ... } orchestration
│   │   ├── src/ssh_probe.rs        # probe_ssh_ready + wait_cloud_init
│   │   └── src/key_store_fs.rs     # filesystem KeyStore impl
│   └── kleya-bootstrap-assets/     # embeds setup_devbox.sh.j2 + ghostty.terminfo
├── .specs/                          # canonical contracts and proposed changes
├── docs/
│   ├── README.md                   # guide and plan index
│   ├── e2e-aws.md                  # manual live checks
│   └── superpowers/plans/          # implementation plans
├── .github/workflows/
│   ├── ci.yml                      # Rust: fmt, clippy, nextest with llvm-cov, deny, floci
│   ├── skill-package.yml           # packages the agent skill, tests its installer
│   ├── windows-session.yml         # exercises the Windows session bridge
│   ├── release.yml                 # cargo-dist; tag-triggered
│   ├── release-skill.yml           # packages the agent skill; called by release.yml
│   └── release-skill-backfill.yml  # manual; adds the skill to an existing release
├── ONBOARDING.md                   # agent handoff and setup
├── README.md                       # end-user docs
└── CONTRIBUTING.md                 # this file
```

Keep provider SDKs outside core and route cloud effects through ports. LaunchService reads the optional bootstrap override directly. See [architecture](.specs/architecture-principles.md).

## Required tooling

```bash
rustup show active-toolchain   # 1.100.1 (pinned by rust-toolchain.toml)
cargo nextest --version        # cargo install cargo-nextest --locked
cargo llvm-cov --version       # cargo install cargo-llvm-cov --locked
cargo deny --version           # cargo install cargo-deny --locked
dist --version                 # cargo install cargo-dist --locked (only for releases)
jj --version                   # https://github.com/jj-vcs/jj  — preferred VCS
lefthook version               # brew install lefthook   — pre-push hook runner
docker --version               # optional; required only for local Floci tests
gh --version                   # for pushing tags + interacting with releases
```

`jj` is preferred but optional — the repo is a colocated jj-on-git checkout, so plain git works too. Agents should use jj.

## Local setup

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya

# Sanity-check the jj overlay (.jj/ is committed):
jj status                       # if not a jj repo: jj git init --colocate

# Install pre-push hook
lefthook install

# Authenticate gh for pushing
gh auth setup-git
```

## Building + testing

```bash
# Build everything
cargo build --workspace

# Tests, without coverage (what the pre-push hook runs)
cargo nextest run --workspace

# Full gate (what CI runs). The llvm-cov line runs the same tests under
# nextest, once, and measures coverage.
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo llvm-cov nextest --workspace --fail-under-lines 50
cargo deny check

# Run a single test
cargo nextest run -p kleya-core --lib error::tests::cancelled_display_contains_instance

# Per-crate test runs need the test-support feature for kleya-core:
cargo nextest run -p kleya-core --features test-support
```

### Floci integration tests (optional)

`crates/kleya-aws/tests/floci/template_lifecycle.rs` and `instance_lifecycle.rs` are marked `#[ignore]` and exercise the AWS adapter against [Floci](https://floci.io/), a local AWS emulator. Requires Docker:

```bash
docker run -d --rm --name kleya-floci -p 4566:4566 \
  floci/floci@sha256:8e4febf54c41f18b68d7970e81143fea68ed5f50c54688fae0f23a122587a7b5

KLEYA_TEST_FLOCI=1 KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566 \
AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=eu-west-1 \
  cargo nextest run -p kleya-aws --run-ignored all
```

> The pinned Floci image validates public keys and user data. Use a valid disposable public key and the production gzip encoder in lifecycle fixtures. The emulator job remains advisory.

## Coding conventions (Tiger-style)

Clippy and Lefthook check a subset. Review covers the remaining rules.

- **70-line function cap** (review rule).
- **100-column line cap.**
- **Two assertions per function minimum** for non-trivial functions (one input precondition, one output postcondition).
- **No `unwrap` / `expect` / `panic!` / `todo!` / `unimplemented!`** in production paths. Workspace clippy config denies them. Use `#[allow(...)]` on test files only.
- **All bounds are named constants** in `crates/kleya-core/src/limits.rs`. Magic numbers anywhere else are a smell.
- **One `Error` enum per crate** via `thiserror`. Adapter errors wrap into `kleya_core::Error::Adapter { provider, source }` at the public boundary. `kleya-core` never sees provider SDK error types.
- **Newtypes at the boundary** (`InstanceId`, `KeyName`, `Region`, etc.) validate at construction. Domain code receives the validated newtype, not `String`.
- **Idempotent `ensure_default_*` methods** on `CloudCompute`. Adapters treat provider-side "already exists" as success after a follow-up `Describe*` confirms the resource matches.

If you need to break a rule (e.g. interior `expect` on a `Lazy<Regex>` that can't fail), gate it with a narrow `#[allow(...)]` and a comment explaining why.

## Testing conventions

- **Unit tests** live in `#[cfg(test)] mod tests` blocks alongside the code they test.
- **Integration tests** (in `crates/*/tests/`) exercise public APIs and orchestration with `InMemoryCompute` + `InMemoryKeyStore` fakes from `kleya_core::test_support` (feature-gated).
- **Boundary tests** — at any named limit, test `value - 1`, `value`, `value + 1`.
- **Negative space** — every limit, every regex, every parser gets at least one positive and one negative test.
- **No mocking the database, no mocking IPC.** Use the in-memory fakes that implement the port traits.
- **Snapshot tests** (via `insta`) for the rendered user-data script. Update with `cargo insta review` only after a deliberate change to the template or its variables.

## Mutation testing

Validator regressions are easy to miss with normal tests — a constructor that silently accepts invalid input still passes the happy-path test. We use [cargo-mutants](https://mutants.rs/) to catch this.

```bash
cargo install cargo-mutants
cargo mutants
```

Scope and exclusions live in `.mutants.toml`. The aim is **no surviving mutants** on the listed files; if a change adds a new domain-type constructor or parser, extend `examine_globs` and add tests that kill any new mutants. Not yet wired into CI.

## VCS workflow (jj-first; git equivalents in parens)

`main` is the integration bookmark. Push directly to `main` — no PR-required workflow, but PRs work fine if you want one.

```bash
# Make changes…
# (jj auto-snapshots the working copy on every command)

# Describe the current revision
jj describe -m "feat(scope): subject"           # git: git commit -m "..."

# Start a new revision on top
jj new                                           # git: (n/a — jj is changeset-oriented)

# Advance the integration bookmark
jj bookmark move main --to @-                    # git: (already at HEAD)

# Push when you're ready
jj git push --bookmark main                      # git: git push origin main
```

### Conventional Commits

Checked in review. Subject prefixes:

- `feat:` / `feat(scope):` — new capability
- `fix:` / `fix(scope):` — bug fix
- `refactor:` — change shape, not behavior
- `test:` — tests only
- `docs:` — docs only
- `chore:` — manifest, tooling, deps
- `ci:` — workflow changes
- `release:` — version bumps / release prep

Body should explain the "why" — the "what" is in the diff.

## CI pipeline

Three workflows run on pushes to `main` and on PRs, each only when a file it depends on has changed. A change to documentation alone starts none of them. In each, a new push to a PR cancels the run for the push before it; runs on `main` are never cancelled.

| Workflow | Jobs | Runs when the change touches |
|---|---|---|
| `ci.yml` | `test`, `floci` | anything except `**.md`, `docs/`, `.specs/`, `skills/`, `scripts/` and the other workflow files |
| `skill-package.yml` | `skill-package` | `skills/`, `scripts/package_skill.py`, `scripts/install-skill.sh`, `release-skill.yml`, or the workflow itself |
| `windows-session.yml` | `windows-session` | `tools/windows-session/`, or the workflow itself |

`ci.yml` lists what it ignores, so a new kind of file runs the Rust jobs until someone says otherwise. Before adding a path to that list, check that no Rust code, test, build script or `cargo deny` reads it. `tools/windows-session/` is not on it: `kleya-cli` embeds the bridge script and its signature. On a PR the paths are those of the whole PR, not of the last push.

`ci.yml` runs:

| Step | Blocks merge? |
|---|---|
| `cargo fmt --check` | Yes |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Yes |
| `cargo llvm-cov nextest --workspace --fail-under-lines 50` (the tests, run once, with coverage) | Yes |
| `cargo deny check` | Yes |
| Floci integration test (`floci` job) | **No** (continue-on-error; see above) |

All third-party GitHub Actions are locked in `.github/workflows/actions.lock` via `gh actions-lock` (`github/gh-actions-lock`). After adding or bumping an action ref in any workflow, run `gh actions-lock` to narrow tags and update the lockfile, and `gh actions-lock --verify` to validate.

## Release process (cargo-dist)

Releases are driven by tag pushes. The workflow is in `.github/workflows/release.yml`, generated by `dist generate --mode=ci`.

release.yml does not run on pull requests (`pr-run-mode = "skip"`), so nothing checks the release process before the tag push. These now show only then:

- a `[workspace.metadata.dist]` config that dist rejects, or a version or tag it cannot match to the workspace. `dist plan` in step 2 below is the check for this; run it before tagging.
- a release.yml that GitHub will not load: a syntax error, or a called workflow that asks for more permission than its calling job grants. CI checks only that `release-skill.yml` asks for no write permission.
- anything in the build, packaging and publishing jobs, as before.

### Cutting a release

A version bump touches six files: the four `crates/*/Cargo.toml`, `Cargo.lock` (the four workspace-member entries), and `README.md` (the status line and the three installer URLs). Keep them in lockstep.

```bash
# 1. Bump versions across the workspace (OLD -> NEW, e.g. 0.1.0-rc.2 -> 0.1.0-rc.3)
OLD=0.1.0-rc.2; NEW=0.1.0-rc.3
sed -i "s/$OLD/$NEW/g" crates/*/Cargo.toml README.md   # macOS: sed -i ''
cargo update --workspace            # refresh Cargo.lock's workspace entries

# 2. Verify dist is happy
dist plan                           # prints the artifact matrix

# 3. Commit + push the bump
jj describe -m "release: v$NEW"     # @ holds the bump
jj new                              # new empty working copy on top
jj bookmark set main -r @-          # point main at the release commit
jj git push --bookmark main         # CI runs

# 4. After CI is green, create + push the tag.
#    jj creates the tag (colocated repo exports it to refs/tags/), but
#    `jj git push` can't push tags (jj 0.41) — so push it with git.
jj tag set v$NEW -r main            # or: git tag -a v$NEW main -m "v$NEW"
git push origin v$NEW               # triggers release.yml

# 5. Wait for the release workflow (~30 min — macOS LTO dominates).
#    It produces:
#      - kleya-cli-{x86_64,aarch64}-unknown-linux-gnu.tar.xz
#      - kleya-cli-aarch64-apple-darwin.tar.xz
#      - kleya-cli-installer.sh
#      - source.tar.gz
#      - sha256.sum, blake3.sum
#      - using-kleya.skill, install-skill.sh (from release-skill.yml)
#    Auto-publishes a GitHub Release at /releases/tag/v$NEW
#    (prerelease flag is auto-set if the version has a -rc/-alpha/-beta suffix).
```

### After `dist generate`

If you ever re-run `dist generate --mode=ci` (e.g. when bumping `cargo-dist-version`), run `gh actions-lock` afterward so `.github/workflows/actions.lock` stays in sync with `release.yml`. The `allow-dirty = ["ci"]` setting in `[workspace.metadata.dist]` lets dist tolerate narrowed action refs in `release.yml`; without it, `dist host` would abort on the tag push. Carry over the two steps dist does not generate: "Publish BLAKE3 digests" in `host` and "Check glibc requirement" in `build-global-artifacts`. The `custom-release-skill` job, with its `contents: read`, is generated from `global-artifacts-jobs` and `github-custom-job-permissions` and needs no carrying over. dist writes its call as `uses: $/.github/workflows/release-skill.yml`, GitHub's same-repository syntax, which `actionlint` 1.7.12 does not yet recognise.

### Agent skill files

`release-skill.yml` packages `skills/using-kleya/` as `using-kleya.skill` and writes `install-skill.sh` with the release tag in place of `__VERSION__`, so the installer takes the skill from its own release. On a tag push release.yml calls it as a `global-artifacts-jobs` custom job, and `host` attaches both files to the release with the dist artifacts and lists them in `blake3.sum`. A failure in it stops the release before `host` creates it. It accepts the tags release.yml's trigger does, with or without a leading `v` or a `package/` prefix, as long as they use only letters, digits and `.`, `_`, `+`, `/`, `-` and do not start with `-`.

Keep every job in `release-skill.yml` at `contents: read`. release.yml grants its calling job no more, and GitHub checks a called workflow's permissions when it loads the caller, whether or not the job would run. A job there that asks for more stops the release from starting at the tag push. CI's `skill-package` job fails if the file asks for a write permission.

It cannot run on `release: published`: release.yml creates the release with the `GITHUB_TOKEN`, and events caused by that token start no workflow. To add the files to a release published without them, run `release-skill-backfill.yml` by hand with the release's tag. It packages the files from the tagged tree and uploads them to the existing release, without changing its `blake3.sum`. A file the release already has is left as it is and reported as skipped, so a run that failed part-way can be run again. It fails for `v0.1.0-rc.1`, whose tree has no skill:

```bash
gh workflow run release-skill-backfill.yml -f tag=v0.1.0-rc.6
```

### Linux glibc floor

The shell installer refuses a Linux system whose glibc is older than `min-glibc-version` in `[workspace.metadata.dist]`, 2.34 so that Amazon Linux 2023 installs. dist would otherwise declare the glibc of the runner that built the binary (2.35 on `ubuntu-22.04`), not what the binary needs. The "Check glibc requirement" step runs [`scripts/check-release-glibc.sh`](scripts/check-release-glibc.sh) on the built artifacts and fails the release if a Linux `kleya` needs a newer `GLIBC_x.y` version than the installer declares. Versions referenced only weakly (flagged `WEAK` in `readelf --version-info`) do not count: the loader runs the binary without them. If it fails, find the dependency that raised the requirement, or raise the floor knowing Amazon Linux 2023 would then be refused. To check by hand, `sh scripts/check-release-glibc.sh DIR` with the installer and the Linux archives in `DIR`.

## Things in flux

- **Floci.** The `floci` job runs in advisory mode. Check the individual job result for template and instance lifecycle failures.

## Pointers

- **Canonical design spec:** [`.specs/`](.specs/) (indexed by [`.specs/README.md`](.specs/README.md)) — product pages and shared guidelines covering overview, domain model, CLI surface, configuration, provider port, bootstrap, launch+connect, error model, testing, architecture principles, design and development guidelines, and credentials+SSO; plus `canonical-types.schema.json`. Every page closes with `Assumptions / Decisions / Open questions`. This is the source of truth for what is checked into `main`.
- See [pending changes](.specs/README.md#change-specs), [design history](.specs/README.md#design-history) and [plans](docs/superpowers/plans/).
- **Agent handoff:** [`ONBOARDING.md`](ONBOARDING.md) — for fresh agent sessions picking up an in-progress plan.

Keep all specifications in `.specs/`. Link to the relevant pages from operational notes and plans. Canonical pages describe the branch and distinguish adopted guidelines from enforcement. Use the dated owner header and closing assumptions, decisions and open questions. Index proposals separately under `.specs/changes/`.

If you're writing an implementation plan, follow [`docs/superpowers/plans/2026-05-19-credentials-login.md`](docs/superpowers/plans/2026-05-19-credentials-login.md) or [`docs/superpowers/plans/2026-05-19-spec-gaps.md`](docs/superpowers/plans/2026-05-19-spec-gaps.md) — bite-sized phases, explicit verification commands, conventional-commit subject per phase, and a documented `jj describe / jj bookmark move main / jj new / jj git push -b main` sequence at the end of each phase.
