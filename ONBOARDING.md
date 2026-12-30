# Onboarding — `kleya`

You are an agent picking up an implementation. Read this top-to-bottom before touching any code.

## What this repo is

A 16-crate Rust workspace shipping six modular binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`) over an owner-only `AF_UNIX` capability bus (`kleya-ipc` `v1`) and versioned stdio JSON-RPC plugins (`node-provider/v1`, `enroll-provider/v1`, `kleya-auth-<name>`). All peer networking runs over post-quantum-authenticated `iroh` QUIC tunnels owned exclusively by `kleyad`.

Read the [specification index](.specs/README.md) and the package/global pages for the area you are changing (`core`, `cli`, `nodes`, `spaces`). Check [change specs](.specs/README.md#change-specs) for any active proposals. For end-user workflows, see [`docs/README.md`](docs/README.md).

## Required tooling

```bash
rustup show active-toolchain   # compare with rust-toolchain.toml (1.100.1)
cargo nextest --version        # cargo install cargo-nextest --locked
cargo llvm-cov --version       # cargo install cargo-llvm-cov --locked
cargo deny --version           # cargo install cargo-deny --locked
jj --version                   # brew install jj (the tests of Spaces need 0.48.0 or newer)
lefthook version               # brew install lefthook
docker --version               # required for Floci AWS-shaped tests (optional locally)
gh auth status                 # for pushing to the remote
```

## Repository conventions

- [Development guidelines](.specs/development-guidelines.md) cover Tiger Style, `jj`, and verification.
- [Architecture principles](.specs/architecture-principles.md) and the [error model](.specs/07-error-model.md) define crate and plugin boundaries.
- [Testing](.specs/08-testing.md) distinguishes unit, loopback multi-daemon E2E, Floci emulator, and live AWS checks.
- [Design guidelines](.specs/design-guidelines.md) cover the terminal interface.
- Never run `jj abandon`, `jj op restore`, or `jj git fetch --force` without explicit user confirmation.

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

If `jj status` reports it is not a `jj` repo (e.g. cloned with git only), run `jj git init --colocate` to add the `jj` overlay without disturbing git state.

## Where to find external context

- Bootstrap shell script (origin material for the embedded AL2023 user-data template): https://gist.github.com/antstanley/2fb19f038ca984093954c7e3f0d508ae
- Development guidelines (Tiger-style rule set): https://gist.github.com/antstanley/5bdaa85e63427fadae1c58ae6db77c27
- Ghostty terminfo source (pinned by commit SHA in the asset header): https://raw.githubusercontent.com/ghostty-org/ghostty/main/include/ghostty.terminfo
- Floci (Docker AWS emulator used for `kleya-node-aws` integration tests): https://floci.io/

## If AWS SDK signatures drift

`aws-sdk-ec2` / `aws-sdk-kms` / `aws-sdk-s3` are confined to `kleya-node-aws`, `kleya-enroll-aws`, `kleya-auth-aws`, and `space-s3`:

1. **Do not downgrade the SDKs** — keep the 1.x line pinned in `Cargo.lock`.
2. Consult the published docs for the current 1.x release and adapt the call within the owning adapter/plugin crate. Never leak cloud SDK types into `kleya-core`, `kleya-net`, `kleya-daemon`, `node-core`, `node-daemon`, or `space-core`.
3. Surface removed conceptual operations cleanly rather than silently no-oping.

## Hand-off back to the user

Each task is independently reviewable. After completing a task you trust:

```bash
jj describe -m "<conventional commit subject>"
jj new                          # start the next task in a fresh working revision
jj bookmark move main --to @-   # advance the integration bookmark
jj git push --bookmark main     # push when the user asks (do not push unprompted)
```

Do not push to `origin` without explicit user instruction.
