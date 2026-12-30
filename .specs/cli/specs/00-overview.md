# CLI (`kleya`) — Design Overview

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** cli

**Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../02-cli-surface.md`](../../02-cli-surface.md).

`kleya` is the single human and coding-agent command-line interface across Kleya's modular daemon and plugin ecosystem. It parses arguments, validates global configuration, unlocks operator keyrings interactively, mints bounded session and Space grants (`kleya-auth-aws` + `kleya-auth-<name>` plugins), invokes out-of-process compute provider plugins (`kleya-node-<provider>`), and drives `kleyad`, `kleya-noded`, and `kleya-spaced` over versioned `0600` Unix sockets.

---

## Goals

1. Provide one coherent verb tree (`node`, `space`, `cap`, `daemon`, `launch`, `list`, `connect`, `terminate`, `update`) for both humans and coding-agent skills.
2. Keep `kleya` thin and fast to build and start: link only `kleya-auth-aws` (120 LOC SSO + STS) for AWS session auth, with zero `iroh`, zero `aws-sdk-ec2`/`ssm`/`iam`/`kms`, zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
3. Enforce strict privilege separation: only short-lived interactive `kleya` invocations unlock operator keychains or run `stderr` consent prompts; root keys zeroize before `kleya` exits. The one exception is [`kleya library start-server`](04-local-library.md#credentials-for-mcp-servers), which reads a stored secret without a terminal, for a server that the operator has allowed to have it, and never unlocks a keychain.
4. Coordinate cross-capability workflows natively (`kleya launch --space`, `kleya terminate` Space lease release, `kleya node harness --space`) without coupling Spaces to compute provider plugins.
5. Support provider-free workflows (`kleya space ...`, `kleya daemon ...`, `kleya cap ...`, bare-metal/macOS Nodes) without installing any `kleya-node-<provider>` plugin or cloud configuration, and a [Library on this machine](04-local-library.md) without a daemon or a Node either.

## Non-goals

- Linking cloud compute provisioning SDKs (delegated to `kleya-node-<provider>` plugins).
- Holding durable network connections or running background event loops (owned by `kleyad`).
- Directly serving NFSv3 mounts or reading S3 buckets (owned by `kleya-spaced`).
- Supporting legacy SSH provisioning, `kleya template`, or local SSH keypair management.

---

## Assumptions and open questions

**Assumptions**

- `kleyad` is installed beside `kleya` (or in `capabilities.bin_dir`) on operator workstations and auto-starts on demand when `kleya` needs mesh transport.

**Decisions**

- *One CLI binary over Tier 1 daemons and Tier 2 stdio plugins.* **Expose `kleya node`, `kleya space`, and `kleya cap` through one `kleya` executable while delegating transport to `kleyad`, compute provisioning to `kleya-node-<provider>`, and Spaces storage to `kleya-spaced`.** Gives humans and agents one discoverable CLI and native cross-capability orchestration without bloating `kleya` with cloud compute or networking SDKs.
- *Keep `kleya-auth-aws` built in and generalize `kleya-auth-<name>` plugins.* **Link only the 120-line SSO/STS verifier in `kleya` alongside `gh`/`gcloud`/`az`/`op`/keychains while allowing custom per-provider `kleya-auth-<name>` binaries.** Preserves out-of-the-box session auth across SSH-free Nodes and Spaces while removing `aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, and `aws-sdk-kms` from `kleya`.
- *Route Space S3 commands through `kleya-spaced`.* **Invoke `kleya-spaced` over local IPC (spawning a short-lived worker when unmounted) for `kleya space init`, `gc`, `recover`, `members`, `revoke`, `rotate-keys`, and `verify-commit`, and for reading the access record before any command that uses the root key.** Keeps `aws-sdk-s3` and `redb` completely out of `kleya-cli`.

**Open questions**

- (None at this stage.)
