# Onboarding — `kleya`

You are an agent picking up an implementation. Read this top-to-bottom before touching any code.

## What this repo is

A Rust CLI (`kleya`) that bootstraps AWS spot instances for agentic coding environments. Workspace of four crates with a `CloudCompute` port so non-AWS providers can be added later. See the spec for the full design.

Read the [specification index](.specs/README.md) and the pages for the area you are changing.
Check the [proposals](.specs/README.md#change-specs) for pending work. The
[original bootstrap plan](docs/superpowers/plans/2026-05-16-kleya-bootstrap.md)
is historical. Use the current task to determine what to implement.

## Required tooling

```bash
rustup show active-toolchain   # compare with rust-toolchain.toml
cargo nextest --version        # cargo install cargo-nextest --locked
cargo llvm-cov --version       # cargo install cargo-llvm-cov --locked
jj --version                   # brew install jj
lefthook version               # brew install lefthook
docker --version               # required for Floci AWS-shaped tests (optional locally)
gh auth status                 # for pushing to the remote
```

## Repository conventions

- [Development guidelines](.specs/development-guidelines.md) cover Tiger Style, jj and verification.
- [Architecture](.specs/architecture-principles.md) and the [error model](.specs/07-error-model.md) define adapter boundaries.
- [Testing](.specs/08-testing.md) distinguishes local checks, emulator coverage and live AWS checks.
- [Design guidelines](.specs/design-guidelines.md) cover the terminal interface.
- Never run `jj abandon`, `jj op restore` or `jj git fetch --force` without explicit user confirmation.

## Local-environment one-time setup

```bash
git clone https://github.com/antstanley/kleya.git
cd kleya
# colocated jj is already set up via .jj/; sanity-check:
jj status
# install pre-push hook
lefthook install
# auth for pushes (skip if already configured)
gh auth setup-git
```

If `jj status` reports it's not a jj repo (e.g., you cloned with git only and `.jj` is in `.gitignore`), run `jj git init --colocate` to add the jj overlay without disturbing git state.

## Where to find external context

- Bootstrap shell script (origin material for the embedded user-data template): https://gist.github.com/antstanley/2fb19f038ca984093954c7e3f0d508ae
- Development guidelines (the full Tiger-style rule set this plan was written against): https://gist.github.com/antstanley/5bdaa85e63427fadae1c58ae6db77c27
- Ghostty terminfo source (pin by commit SHA in the asset header): https://raw.githubusercontent.com/ghostty-org/ghostty/main/include/ghostty.terminfo
- Floci (Docker AWS emulator used for the integration test tier; replaces LocalStack): https://floci.io/

## If something in the plan doesn't compile

The `aws-sdk-ec2` crate is on a fast release cadence; method names like `tags()` / `instance_id()` / `InstanceType::from(...)` may have shifted by the time you run `cargo build`. If a call signature differs:

1. **Do not downgrade the SDK** — keep `aws-sdk-ec2 = "1"`.
2. Consult the published docs for the current 1.x release and adapt the call. The structure of the adapter (the trait impl boundaries) stays the same.
3. If the conceptual operation has been removed (very unlikely on a stable 1.x), surface it — don't silently no-op.

## Hand-off back to the user

Each task is independently reviewable. After completing a task you trust:

```bash
jj describe -m "<conventional commit subject>"
jj new                          # start the next task in a fresh working revision
jj bookmark move main --to @-   # advance the integration bookmark
jj git push --bookmark main     # push when the user asks (do not push unprompted)
```

Do not push to `origin` without explicit user instruction.
