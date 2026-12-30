# Contributing to kleya

This guide is written for both humans and coding agents. It covers the repo layout, required tooling, coding conventions, the test/CI gate, and the release process. The canonical design specification lives in [`.specs/`](.specs/) — numbered product pages, per-package specs (`core`, `cli`, `nodes`, `spaces`), shared guidelines, and JSON Schema sidecars, indexed by [`.specs/README.md`](.specs/README.md). Read [`.specs/00-overview.md`](.specs/00-overview.md) before making non-trivial changes. See [design history](.specs/README.md#design-history) for earlier decisions.

## Repo layout

```text
kleya/
├── Cargo.toml                      # workspace (16 crates) + dependency catalog + [workspace.metadata.dist] + [profile.dist]
├── package.json                    # root pnpm workspace manifest (infra/downloads checks)
├── pnpm-workspace.yaml             # pnpm workspace packages (infra/*)
├── install.sh                      # hardened https://dl.kleya.dev installer (BLAKE3 + Sigstore)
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
│   ├── library-store/              # applies a Library to a home directory: ownership, merge, journal, lock
│   ├── node-daemon/                # `kleya-noded` binary: remote Node machine/job/PTY/copy capability daemon
│   ├── kleya-node-aws/             # `kleya-node-aws` binary: node-provider/v1 EC2/SSM/IAM/KMS plugin + Floci tests
│   ├── space-core/                 # Spaces domain model, hybrid PQ crypto, FastCDC, .spack, leases, VCS helpers
│   ├── space-s3/                   # S3-compatible ObjectStore adapter (AWS S3, R2, Tigris, MinIO)
│   ├── space-nfs/                  # pure-Rust loopback MOUNTv3/NFSv3 server + encrypted redb cache
│   ├── space-daemon/               # `kleya-spaced` binary: per-Space capability daemon + worker
│   └── kleya-cli/                  # `kleya` binary: unified CLI over kleya-ipc + Tier 2 stdio plugins
├── .specs/                         # canonical contracts, schemas, and merged change specs
├── docs/                           # user-facing guides, CLI reference, troubleshooting, live AWS checks
├── infra/
│   └── downloads/                  # AWS CDK stack for https://dl.kleya.dev (S3 + CloudFront + OIDC)
├── skills/
│   └── using-kleya/                # companion coding-agent skill (SKILL.md + dev evals/)
├── scripts/                        # skill packaging/installer, glibc release checker, installer tests
├── tools/
│   ├── library-harness-check/      # runs the Library adapters in real coding harnesses, by hand
│   └── windows-session/            # signed WSL PowerShell bridge for Windows Credential Manager
├── .github/workflows/
│   ├── ci.yml                      # Rust: fmt, clippy, nextest with llvm-cov, deny, macOS tests, floci
│   ├── downloads-ci.yml            # CDK lint/format/typecheck/test/synth, install.sh tests, actions-lock
│   ├── skill-package.yml           # packages the agent skill, tests its installer
│   ├── windows-session.yml         # exercises the Windows session bridge
│   ├── release.yml                 # multi-binary build, BLAKE3+Sigstore signing, dl.kleya.dev + GitHub Release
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
node --version                 # >= 22 (for infra/downloads CDK stack)
pnpm --version                 # 12.29.0 (for infra/downloads CDK stack)
jj --version                   # https://github.com/jj-vcs/jj  — preferred VCS; the tests of Spaces need 0.48.0 or newer
lefthook version               # brew install lefthook   — pre-push hook runner
docker --version               # optional; required only for local Floci tests
gh --version                   # for releases + `gh actions-lock`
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
cargo llvm-cov nextest --workspace --fail-under-lines 50 --failure-mode all
cargo deny check

# Run a single test
cargo nextest run -p kleya-core --lib error::tests::cancelled_display_contains_instance

# Tests that mount Spaces sync many files. On a Mac with a slow system disk, let them use another
# one. The path has to be short.
KLEYA_SHORT_TEST_DIR=/Volumes/Fast/t cargo nextest run -p space-daemon
```

A RAM disk is the fastest place for them on a Mac. It takes its size from your memory while it is full, and 1.2 GiB is enough for `space-core` and `space-daemon`. The files go when you detach it. The tests in the table below need an internal volume instead:

```bash
disk=$(hdiutil attach -nomount ram://2621440 | awk '{print $1}')
diskutil erasevolume APFS ktest "$disk" && mkdir /Volumes/ktest/t
TMPDIR=/Volumes/ktest/t KLEYA_SHORT_TEST_DIR=/Volumes/ktest/t \
  cargo nextest run -j 5 -p space-daemon -E 'not test(host_files)'
hdiutil detach "$disk"
```

### What some tests need on a Mac

Nothing is skipped on macOS, so these tests fail on a machine that lacks what they need, and say so:

| Tests | Need |
|---|---|
| Of a full disk: `nfs_disk` in `space-nfs`, and `a_file_that_does_not_fit_on_the_disk_is_not_published` in `kleya-cli` | A temporary directory on an internal volume. macOS refuses to attach a disk image that lies on an external one (`hdiutil: attach failed - Permission denied`) |
| `a_file_keeps_a_group_that_is_not_the_first_one_of_the_operator` in `library-store`, and those of `host_files` in `space-daemon` | The same, because external volumes and RAM disks ignore the owner and group of a file |
| Of other users, in `kernel_mount` of `space-nfs`: `other_users_and_root_are_refused_through_the_kernel`, `delayed_writes_carry_the_uid_of_the_owner_whoever_causes_them`, `another_user_cannot_talk_to_the_server` and `another_user_cannot_use_the_token_before_the_owner` | `sudo` without a password, as the runners of GitHub have it |

If your `TMPDIR` is on an external volume, run the first two rows with that of the system. Tests that write much are also faster there:

```bash
TMPDIR=$(getconf DARWIN_USER_TEMP_DIR) cargo nextest run -p space-nfs -p library-store
```

To leave out what needs `sudo`, add `-E 'not (binary(kernel_mount) & test(/other_user|whoever/))'`. CI runs these tests.

### Floci integration tests (optional)

`crates/kleya-node-aws/tests/floci_node_lifecycle.rs` is marked `#[ignore]` and exercises `kleya-node-aws` against [Floci](https://floci.io/), a local AWS emulator. Requires Docker:

```bash
docker run -d --rm --name kleya-floci -p 4566:4566 \
  floci/floci@sha256:a1e100040c3930a17ac3cf475a26688bd9c11b87ddfed37a3064259312338687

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
cargo mutants --config .mutants.toml --file <path of the changed file>
```

`cargo mutants` does not find `.mutants.toml` by itself. Each mutant builds the crate and runs its tests, so name the files that you changed.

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

Five CI workflows run on pushes to `main` and on PRs, each only when a file it depends on has changed. A change to documentation alone runs `docs-ci.yml` and skips Rust CI. In each, a new push to a PR cancels the run for the push before it. On `main`, a merge cancels the run of `ci.yml` for the merge before it, if that has not ended, because macOS runners are scarce and the newer run has the older files too. The other workflows never cancel a run on `main`.

| Workflow | Jobs | Runs when the change touches |
|---|---|---|
| `ci.yml` | `passed`, `test`, `macos`, `floci` | anything except `**.md`, `docs/`, `.specs/`, `skills/`, `scripts/`, `apps/website/`, `config/`, `infra/`, `install.sh`, root pnpm manifests, and the other workflow files |
| `docs-ci.yml` | `docs`, `actions-lock` | `docs/`, `apps/website/`, `config/`, `scripts/check-blogwright-config.mjs`, `.github/workflows/docs-*.yml`, `actions.lock`, or root pnpm manifests |
| `downloads-ci.yml` | `downloads-infra`, `installer-tests`, `actions-lock` | `infra/downloads/`, `install.sh`, `scripts/check-release-glibc.sh`, `scripts/__tests__/`, `release.yml`, `downloads-ci.yml`, `actions.lock`, or root pnpm manifests |
| `skill-package.yml` | `skill-package` | `skills/`, `scripts/package_skill.py`, `scripts/install-skill.sh`, `release-skill.yml`, or the workflow itself |
| `windows-session.yml` | `windows-session` | `tools/windows-session/`, or the workflow itself |

Docs publishing runs via [`.github/workflows/docs-staging.yml`](.github/workflows/docs-staging.yml) (`https://staging.kleya.dev` in `kleya-sandbox` on pushes to `main`) and the dedicated production release pipeline [`.github/workflows/docs-release.yml`](.github/workflows/docs-release.yml) (`https://kleya.dev` in `kleya-sandbox` on `docs-v*` tags, published releases, or manual dispatch), backed by `blogwright` + `blogwright-analytics`. See [`infra/README.md`](infra/README.md) for the AWS bootstrap runbook.

`ci.yml` lists what it ignores, so a new kind of file runs the Rust jobs until someone says otherwise. Before adding a path to that list, check that no Rust code, test, build script or `cargo deny` reads it. `tools/windows-session/` is not on it: `kleya-cli` embeds the bridge script and its signature. On a PR the paths are those of the whole PR, not of the last push.

After a merge, `ci.yml` skips each job that passed on the PR if `main` now has exactly the files of the PR's last commit. The `passed` job looks that up. Bring a PR up to date with `main` before you merge it, or everything runs again. macOS 15 and 27 always run on `main`, because a PR does not cover them. To run every job, for example to renew the caches after a change of dependencies, use `gh workflow run ci.yml --ref main`. No merge cancels such a run, nor one on `main` that you start again with `gh run rerun`.

A commit of `main` can therefore show `ci` as cancelled. That is no failure: look at the run of the next commit that started one. A merge of files that `ci.yml` ignores starts none, and cancels none. If the newer run fails, the cause can be in any commit since the last run that passed. PRs start from the caches that runs on `main` save, and a cancelled job saves none, so start a run by hand if several merges in a row have changed dependencies.

`ci.yml` runs:

| Step | Blocks merge? |
|---|---|
| `cargo metadata --locked` (`Cargo.lock` is current; first, because an unlocked command repairs it) | Yes |
| `cargo fmt --check` | Yes |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Yes |
| `dist manifest` (lists what a release would publish; fails on a broken `[workspace.metadata.dist]`) | Yes |
| `cargo llvm-cov nextest --workspace --fail-under-lines 50 --failure-mode all` (the tests, run once, with coverage) | Yes |
| `cargo deny check` | Yes |
| Mount, terminal, Library and `kleyad` tests on macOS 26 (`macos` job; a push to `main` also runs them on macOS 15 and 27) | Yes |
| Floci integration test (`floci` job) | **No** (continue-on-error; see above) |

Commit `Cargo.lock` with every change to a manifest. If the first step fails, run `cargo update --workspace`, review any third-party version that changed, and commit the file.

The `release_names` test compares `RELEASE_BINARIES` in `crates/kleya-cli/src/update/release.rs`, from which `kleya update` takes its archive names, with that manifest. If you add, rename or drop a binary, a package or a target, change both. Without `KLEYA_DIST_MANIFEST` the test passes outside CI without comparing. To run it in full:

```bash
dist manifest --artifacts=all --no-local-paths --output-format=json > /tmp/dist-manifest.json
KLEYA_DIST_MANIFEST=/tmp/dist-manifest.json cargo nextest run -p kleya-cli --test release_names
```

All third-party GitHub Actions are locked in `.github/workflows/actions.lock` via `gh actions-lock` (`github/gh-actions-lock`). After adding or bumping an action ref in any workflow, run `gh actions-lock` to narrow tags and update the lockfile, and `gh actions-lock --verify` to validate.

## Release process

Releases are driven by semver tag pushes (`v*.*.*`) via [`.github/workflows/release.yml`](.github/workflows/release.yml). It validates `Cargo.lock` and crate versions, builds all 6 workspace binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) across `x86_64-unknown-linux-gnu` (`ubuntu-22.04`), `aarch64-unknown-linux-gnu` (`ubuntu-22.04-arm`), and `aarch64-apple-darwin` (`macos-15`), verifies the Linux glibc 2.34 floor, generates `blake3.sum` (checking every expected archive is listed) and `SHA256SUMS`, signs every artifact with keyless Sigstore (`cosign`), publishes immutably to [`https://dl.kleya.dev`](https://dl.kleya.dev), updates `latest.json` / `latest-prerelease.json` monotonically, and creates the GitHub Release.

`[workspace.metadata.dist]` in `Cargo.toml` is kept in lockstep with `release.yml` so `ci.yml`'s `dist manifest` step and the `release_names` test catch package, binary, or target drift against `crates/kleya-cli/src/update/release.rs` before a tag is pushed.

### One-time `kleya-sandbox` downloads infrastructure setup

The `dl.kleya.dev` CloudFront + S3 + OIDC upload role stack lives in [`infra/downloads/`](infra/downloads/README.md). Deploy it once to the `kleya-sandbox` AWS account in `us-east-1`:

```bash
pnpm install --frozen-lockfile
pnpm infra:downloads:check
pnpm --dir infra/downloads exec cdk bootstrap --profile kleya-sandbox aws://827035358615/us-east-1
pnpm --dir infra/downloads exec cdk deploy --profile kleya-sandbox \
  -c account=827035358615 \
  -c hostedZoneId=Z084875113PBUSM4EK8OK
```

Then configure the GitHub **`downloads`** environment variables (`AWS_DOWNLOADS_ROLE_ARN` and `AWS_DOWNLOADS_BUCKET`) from the stack outputs as documented in [`infra/downloads/README.md`](infra/downloads/README.md).

### Cutting a release

Keep versions in lockstep across all 15 `crates/*/Cargo.toml`, `Cargo.lock`, `README.md`, `docs/getting-started.md`, and the home page of the website, `apps/website/src/content/docs/index.mdx`. Give `## Unreleased` in `CHANGELOG.md` the name of the release:

```bash
# 1. Bump versions across the workspace (OLD -> NEW, e.g. 0.1.0-rc.8 -> 0.1.0-rc.9)
OLD=0.1.0-rc.8; NEW=0.1.0-rc.9
sed -i "s/$OLD/$NEW/g" crates/*/Cargo.toml README.md docs/getting-started.md apps/website/src/content/docs/index.mdx   # macOS: sed -i ''
cargo update --workspace            # refresh Cargo.lock's workspace entries; commit it with the bump

# 2. Verify local gates (Rust + downloads infra + installer tests + actions-lock)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --workspace --no-fail-fast
cargo deny check
pnpm infra:downloads:check
bash scripts/__tests__/installer-verify.test.sh
gh actions-lock --verify

# 3. Commit + push the bump
jj describe -m "release: v$NEW"     # @ holds the bump
jj new                              # new empty working copy on top
jj bookmark set main -r @-          # point main at the release commit
jj git push --bookmark main         # CI runs

# 4. After CI is green, create + push the tag.
jj tag set v$NEW -r main            # or: git tag -a v$NEW main -m "v$NEW"
git push origin v$NEW               # triggers release.yml

# 5. Wait for release.yml (~30 min — macOS LTO dominates):
#    - validate: checks tag matches all 16 crates + Cargo.lock
#    - build-binaries: checks Cargo.lock, builds & smoke-tests all 6 binaries x 3 targets,
#      packages `<package>-<target>.tar.xz` archives, checks glibc <= 2.34 on Linux, stages
#      raw Linux binaries, and attaches SLSA build provenance attestations
#    - release-skill: packages using-kleya.skill + tag-pinned install-skill.sh
#    - sign-artifacts: generates blake3.sum + *.blake3 + SHA256SUMS and signs &
#      verifies all 35 release files with Sigstore keyless cosign
#    - publish-downloads: uploads immutably (--if-none-match '*') to s3://<bucket>/releases/v<NEW>/
#    - publish-latest: verifies dl.kleya.dev serves blake3.sum, then monotonically
#      updates latest-prerelease.json (or latest.json + root installers on stable)
#    - create-release: creates the GitHub Release attaching all signed artifacts
```

### Agent skill files

`release-skill.yml` packages `skills/using-kleya/` as `using-kleya.skill` and writes `install-skill.sh` with the release tag in place of `__VERSION__`, so the installer fetches the skill from `https://dl.kleya.dev/releases/<tag>/using-kleya.skill`. On a tag push `release.yml` calls `release-skill.yml`, and `sign-artifacts` includes both files in `blake3.sum`, `SHA256SUMS`, and Sigstore signing.

Keep every job in `release-skill.yml` at `contents: read`. CI's `skill-package` job fails if the file asks for a write permission. To backfill skill assets onto an existing GitHub release:

```bash
gh workflow run release-skill-backfill.yml -f tag=v0.1.0-rc.7
```

### Linux glibc floor

`install.sh` enforces glibc >= 2.34 on Linux so Amazon Linux 2023 installs cleanly. The "Check Linux glibc floor (2.34)" step in `release.yml` runs [`scripts/check-release-glibc.sh`](scripts/check-release-glibc.sh) on every Linux target's built archives, verifying all 6 binaries are present and require at most non-`WEAK` `GLIBC_2.34` symbols. To check manually: `sh scripts/check-release-glibc.sh DIR 2.34`.

## Pointers

- **User-facing documentation:** [`docs/README.md`](docs/README.md) — getting started, architecture, configuration, Nodes, Spaces, credentials, CLI reference, and troubleshooting.
- **Canonical design spec:** [`.specs/`](.specs/) (indexed by [`.specs/README.md`](.specs/README.md)) — global and per-package specifications plus JSON Schemas.
- **Change specs:** [`.specs/README.md#change-specs`](.specs/README.md#change-specs) and [design history](.specs/README.md#design-history).
- **Agent handoff:** [`ONBOARDING.md`](ONBOARDING.md) — quick orientation for fresh agent sessions.

Keep all formal specifications under `.specs/`. Link back to the relevant spec pages from user guides and operational notes.
