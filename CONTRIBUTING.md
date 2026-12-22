# Contributing to kleya

This guide is written for both humans and coding agents. It covers the repo layout, required tooling, coding conventions, the test/CI gate, and the release process. The canonical design specification lives in [`.specs/`](.specs/) — numbered product pages, per-package specs (`core`, `cli`, `nodes`, `spaces`), shared guidelines, and JSON Schema sidecars, indexed by [`.specs/README.md`](.specs/README.md). Read [`.specs/00-overview.md`](.specs/00-overview.md) before making non-trivial changes. See [design history](.specs/README.md#design-history) for earlier decisions.

## Repo layout

```text
kleya/
├── Cargo.toml                      # workspace (15 crates) + dependency catalog + cargo-dist config
├── rust-toolchain.toml             # pinned to 1.100.1
├── clippy.toml
├── deny.toml                       # cargo-deny config (licenses + advisories)
├── lefthook.yml                    # pre-push hook: fmt + clippy + nextest
├── .config/nextest.toml            # concurrency groups for timed daemon/loopback tests
├── crates/
│   ├── kleya-core/                 # provider-neutral config, errors, limits, primitives, sources, bootstrap render
│   ├── kleya-bootstrap-assets/     # embedded AL2023 bootstrap template, service guard, ghostty.terminfo
│   ├── kleya-ipc/                  # AF_UNIX capability bus protocol (v1), runtime paths, bin_dir trust checks
│   ├── kleya-net/                  # sole crate linking iroh 1.7; ML-KEM-768 / ML-DSA-65 enrollment + ALPN router
│   ├── kleya-daemon/               # `kleyad` binary: headless Core daemon (zero cloud SDKs)
│   ├── kleya-auth-aws/             # lightweight AWS SSO + STS GetCallerIdentity verifier for `kleya`
│   ├── kleya-enroll-aws/           # `kleya-enroll-aws` binary: enroll-provider/v1 IMDSv2 + KMS Decrypt helper
│   ├── node-core/                  # Nodes wire protocol, readiness probes, RemoteMachine/RemoteJob, node-provider/v1
│   ├── node-daemon/                # `kleya-noded` binary: remote Node machine/job/PTY/copy capability daemon
│   ├── kleya-node-aws/             # `kleya-node-aws` binary: node-provider/v1 EC2/SSM/IAM/KMS plugin + Floci tests
│   ├── space-core/                 # Spaces domain model, hybrid PQ crypto, FastCDC, .spack, leases, VCS helpers
│   ├── space-s3/                   # S3-compatible ObjectStore adapter (AWS S3, R2, Tigris, MinIO)
│   ├── space-nfs/                  # pure-Rust loopback MOUNTv3/NFSv3 server + encrypted redb cache
│   ├── space-daemon/               # `kleya-spaced` binary: per-Space capability daemon + worker
│   └── kleya-cli/                  # `kleya` binary: unified CLI over kleya-ipc + Tier 2 stdio plugins
├── .specs/                         # canonical contracts, schemas, and merged change specs
├── docs/                           # user-facing guides, CLI reference, troubleshooting, live AWS checks
├── skills/
│   └── using-kleya/                # companion coding-agent skill (SKILL.md + dev evals/)
├── scripts/                        # skill packaging/installer, glibc release checker, wire benchmark
├── tools/
│   └── windows-session/            # signed WSL PowerShell bridge for Windows Credential Manager
├── .github/workflows/
│   ├── ci.yml                      # Rust: fmt, clippy, nextest with llvm-cov, deny, macOS mounts, floci
│   ├── skill-package.yml           # packages the agent skill, tests its installer
│   ├── windows-session.yml         # exercises the Windows session bridge
│   ├── release.yml                 # cargo-dist; tag-triggered
│   ├── release-skill.yml           # packages the agent skill; called by release.yml
│   └── release-skill-backfill.yml  # manual; adds the skill to an existing release
├── ONBOARDING.md                   # agent handoff and setup
├── README.md                       # project overview and docs navigation
└── CONTRIBUTING.md                 # this file
```

Keep cloud SDKs, `iroh`, and OS mount crates strictly inside their designated crates (`kleya-net`, `kleya-node-aws`, `kleya-enroll-aws`, `kleya-auth-aws`, `space-s3`, `space-nfs`). See [architecture principles](.specs/architecture-principles.md).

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

`jj` is preferred but optional — the repo is a colocated jj-on-git checkout, so plain git works too. Agents should use `jj`.

## Local setup

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya

# Sanity-check the jj overlay:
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
# nextest, once, and measures coverage. Cargo.lock is checked first, because
# any unlocked Cargo command repairs a stale file without a word.
cargo metadata --locked --format-version 1 > /dev/null
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo llvm-cov nextest --workspace --fail-under-lines 50
cargo deny check

# Run a single test
cargo nextest run -p kleya-core --lib error::tests::cancelled_display_contains_instance
```

### Floci integration tests (optional)

`crates/kleya-node-aws/tests/floci_node_lifecycle.rs` is marked `#[ignore]` and exercises `kleya-node-aws` against [Floci](https://floci.io/), a local AWS emulator. Requires Docker:

```bash
docker run -d --rm --name kleya-floci -p 4566:4566 \
  floci/floci@sha256:8e4febf54c41f18b68d7970e81143fea68ed5f50c54688fae0f23a122587a7b5

KLEYA_TEST_FLOCI=1 KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566 \
AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_SESSION_TOKEN=test \
AWS_REGION=eu-west-1 \
  cargo nextest run -p kleya-node-aws --run-ignored all
```

> The Floci emulator job runs in advisory mode (`continue-on-error: true`). See [`docs/e2e-aws.md`](docs/e2e-aws.md) for live AWS verification.

## Coding conventions (Tiger-style)

Clippy and Lefthook check a subset. Review covers the remaining rules.

- **70-line function cap** (review rule).
- **100-column line cap.**
- **Two assertions per function minimum** for non-trivial functions (one input precondition, one output postcondition).
- **No `unwrap` / `expect` / `panic!` / `todo!` / `unimplemented!`** in production paths. Workspace clippy config denies them (`unsafe_code = "forbid"`). Use `#[allow(...)]` on test code only.
- **All bounds are named constants** in `crates/kleya-core/src/limits.rs` (or the owning component's `limits.rs`). Magic numbers anywhere else are a smell.
- **One `Error` enum per crate** via `thiserror`. Plugin and adapter errors translate cleanly at the boundary (`kleya_core::Error::PluginFailed` or `Error::Adapter`) so `kleya-core` never sees cloud SDK types.
- **Newtypes at the boundary** (`PluginName`, `CapabilityName`, `Blake3Digest`, `IrohEndpointId`, `ProviderNodeId`, `SpaceName`, `WorkspaceName`, etc.) validate at construction. Domain code receives validated newtypes, not raw `String`.
- **Idempotent resource management** in compute provider plugins (`kleya-node-aws` reuses `kleya-service` SG and uses `launch_nonce` as EC2 `ClientToken`).

If you need to break a rule (e.g. an interior `expect` on a compiled regex that cannot fail), gate it with a narrow `#[allow(...)]` and a comment explaining why.

## Testing conventions

- **Unit tests** live in `#[cfg(test)] mod tests` blocks alongside the code they test.
- **Component & loopback E2E tests** (in `crates/*/tests/`) exercise real `kleyad`, `kleya-noded`, `kleya-spaced`, and `kleya` over `AF_UNIX`, loopback `iroh`, and loopback `NFSv3`.
- **Boundary tests** — at any named limit, test `value - 1`, `value`, `value + 1`.
- **Negative space** — every limit, every regex, every parser gets at least one positive and one negative test.
- **No mocking IPC or databases** — use in-memory port fakes (`space-core::fakes`, mock `node-provider/v1` binaries, loopback daemons).
- **Snapshot tests** (via `insta`) cover AL2023 Node bootstrap rendering in `crates/kleya-node-aws/`. Update with `cargo insta review` only after a deliberate change.

## Mutation testing

Validator regressions are easy to miss with normal tests — a constructor that silently accepts invalid input still passes the happy-path test. We use [cargo-mutants](https://mutants.rs/) to catch this.

```bash
cargo install cargo-mutants
cargo mutants
```

Scope and exclusions live in `.mutants.toml`. The aim is **no surviving mutants** on the listed files; if a change adds a new domain-type constructor or parser, extend `examine_globs` and add tests that kill any new mutants. Not yet wired into CI.

## VCS workflow (jj-first; git equivalents in parens)

`main` is the integration bookmark. Push directly to `main` — or open a pull request when review is desired.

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
| `ci.yml` | `test`, `macos`, `floci` | anything except `**.md`, `docs/`, `.specs/`, `skills/`, `scripts/` and the other workflow files |
| `skill-package.yml` | `skill-package` | `skills/`, `scripts/package_skill.py`, `scripts/install-skill.sh`, `release-skill.yml`, or the workflow itself |
| `windows-session.yml` | `windows-session` | `tools/windows-session/`, or the workflow itself |

`ci.yml` lists what it ignores, so a new kind of file runs the Rust jobs until someone says otherwise. Before adding a path to that list, check that no Rust code, test, build script or `cargo deny` reads it. `tools/windows-session/` is not on it: `kleya-cli` embeds the bridge script and its signature. On a PR the paths are those of the whole PR, not of the last push.

`ci.yml` runs:

| Step | Blocks merge? |
|---|---|
| `cargo metadata --locked` (`Cargo.lock` is current; first, because an unlocked command repairs it) | Yes |
| `cargo fmt --check` | Yes |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Yes |
| `dist manifest` (lists what a release would publish; fails on a broken `[workspace.metadata.dist]`) | Yes |
| `cargo llvm-cov nextest --workspace --fail-under-lines 50` (the tests, run once, with coverage) | Yes |
| `cargo deny check` | Yes |
| Mount and terminal tests on macOS 15, 26 and 27 (`macos` job) | Yes |
| Floci integration test (`floci` job) | **No** (continue-on-error; see above) |

Commit `Cargo.lock` with every change to a manifest. If the first step fails, run `cargo update --workspace`, review any third-party version that changed, and commit the file.

The `release_names` test compares `RELEASE_BINARIES` in `crates/kleya-cli/src/update/release.rs`, from which `kleya update` takes its archive names, with that manifest. If you add, rename or drop a binary, a package or a target, change both. Without `KLEYA_DIST_MANIFEST` the test passes outside CI without comparing. To run it in full:

```bash
dist manifest --artifacts=all --no-local-paths --output-format=json > /tmp/dist-manifest.json
KLEYA_DIST_MANIFEST=/tmp/dist-manifest.json cargo nextest run -p kleya-cli --test release_names
```

All third-party GitHub Actions are locked in `.github/workflows/actions.lock` via `gh actions-lock` (`github/gh-actions-lock`). After adding or bumping an action ref in any workflow, run `gh actions-lock` to narrow tags and update the lockfile, and `gh actions-lock --verify` to validate.

## Release process (cargo-dist)

Releases are driven by tag pushes. The workflow is in `.github/workflows/release.yml`, generated by `dist generate --mode=ci`.

`release.yml` does not run on pull requests (`pr-run-mode = "skip"`). The `test` job of `ci.yml` runs `dist manifest` instead, so a broken `[workspace.metadata.dist]`, packages whose versions differ, and an archive name `kleya update` would not find are caught before a tag. A release also checks `Cargo.lock` before it compiles, and is not published if `blake3.sum` lacks an archive.

### Cutting a release

Keep versions in lockstep across `crates/*/Cargo.toml`, `Cargo.lock`, `README.md`, and `docs/getting-started.md`:

```bash
# 1. Bump versions across the workspace (OLD -> NEW, e.g. 0.1.0-rc.7 -> 0.1.0-rc.8)
OLD=0.1.0-rc.7; NEW=0.1.0-rc.8
sed -i "s/$OLD/$NEW/g" crates/*/Cargo.toml README.md docs/getting-started.md   # macOS: sed -i ''
cargo update --workspace            # refresh Cargo.lock's workspace entries; commit it with the bump

# 2. Verify dist is happy
dist plan                           # prints the artifact matrix

# 3. Commit + push the bump
jj describe -m "release: v$NEW"     # @ holds the bump
jj new                              # new empty working copy on top
jj bookmark set main -r @-          # point main at the release commit
jj git push --bookmark main         # CI runs

# 4. After CI is green, create + push the tag.
jj tag set v$NEW -r main            # or: git tag -a v$NEW main -m "v$NEW"
git push origin v$NEW               # triggers release.yml

# 5. Wait for the release workflow (~30 min — macOS LTO dominates).
#    It publishes archives for {x86_64,aarch64}-unknown-linux-gnu and
#    aarch64-apple-darwin and an installer for each of the six packages,
#    sha256.sum, blake3.sum, using-kleya.skill, and install-skill.sh.
```

### After `dist generate`

`release.yml` is generated from `[workspace.metadata.dist]` and [`.github/release-build-setup.yml`](.github/release-build-setup.yml), and then edited by hand. If you ever regenerate it (e.g. when bumping `cargo-dist-version`, which ci.yml repeats in its "List what dist would publish" step):

1. Remove `allow-dirty = ["ci"]` from `Cargo.toml`, run `dist generate --mode=ci`, and restore the line. With it, `dist generate` refuses to run. The setting lets `dist host` tolerate the edits below.
2. Restore the pinned action refs. The generated file has wide ones, for `actions/checkout` even an older major version.
3. Restore the two steps dist does not generate: "Publish BLAKE3 digests" in `host`, with its check of every archive, and "Check glibc requirement" in `build-global-artifacts`.
4. Check that `build-local-artifacts` still has "Check Cargo.lock" before "Install dist". It comes from the setup file.
5. Run `gh actions-lock` and `gh actions-lock --verify`, so that `.github/workflows/actions.lock` stays in sync.

### Agent skill files

`release-skill.yml` packages `skills/using-kleya/` as `using-kleya.skill` and writes `install-skill.sh` with the release tag in place of `__VERSION__`, so the installer takes the skill from its own release. On a tag push `release.yml` calls it as a `global-artifacts-jobs` custom job, and `host` attaches both files to the release and lists them in `blake3.sum`.

Keep every job in `release-skill.yml` at `contents: read`. CI's `skill-package` job fails if the file asks for a write permission. To backfill skill assets onto an existing release:

```bash
gh workflow run release-skill-backfill.yml -f tag=v0.1.0-rc.7
```

### Linux glibc floor

The shell installer enforces `min-glibc-version = "2.34"` in `[workspace.metadata.dist]` so Amazon Linux 2023 installs cleanly. The "Check glibc requirement" step runs [`scripts/check-release-glibc.sh`](scripts/check-release-glibc.sh) on built Linux archives and fails the release if a binary requires a newer non-`WEAK` `GLIBC_x.y` symbol version. To check manually: `sh scripts/check-release-glibc.sh DIR`.

## Pointers

- **User-facing documentation:** [`docs/README.md`](docs/README.md) — getting started, architecture, configuration, Nodes, Spaces, credentials, CLI reference, and troubleshooting.
- **Canonical design spec:** [`.specs/`](.specs/) (indexed by [`.specs/README.md`](.specs/README.md)) — global and per-package specifications plus JSON Schemas.
- **Change specs:** [`.specs/README.md#change-specs`](.specs/README.md#change-specs) and [design history](.specs/README.md#design-history).
- **Agent handoff:** [`ONBOARDING.md`](ONBOARDING.md) — quick orientation for fresh agent sessions.

Keep all formal specifications under `.specs/`. Link back to the relevant spec pages from user guides and operational notes.
