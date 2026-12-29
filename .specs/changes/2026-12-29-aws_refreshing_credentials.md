# Change: Refreshing non-persistent AWS credentials for Spaces and long-running hosts

**Status:** Proposed · **Date:** 2026-12-29 · **Owner:** Ant Stanley · **Target:** spaces, cli, credentials, testing

`kleya-spaced` (`space-s3`) will compile in the full refreshing AWS SDK credential chain (`default-https-client`, `sso`, `credentials-process`, `credentials-login`, and `rt-tokio`), recognize `credential_process` profiles (including AWS IAM Roles Anywhere via `aws_signing_helper`) in storage diagnostics, and support live in-memory rotation of delivered temporary S3 credentials (`RefreshS3Credentials`) over `kleya/core/1`. Operators on macOS and Linux workstations can then run multi-day Spaces mounts and orchestrations without persistent IAM user access keys (`AKIA*`), and remote Nodes can refresh scoped temporary S3 credentials without unmounting a Space or sharing a broad bucket role.

---

## Motivation

Standalone builds of `kleya-spaced` currently disable `aws-config`'s default features (`crates/space-s3/Cargo.toml:15` sets `default-features = false, features = ["rt-tokio"]`), leaving out `default-https-client`, `sso`, `credentials-process`, and `credentials-login`. As a result, a standalone `kleya-spaced` binary cannot refresh `[sso-session]` tokens, invoke `aws login` credentials, run a `credential_process` such as AWS IAM Roles Anywhere (`aws_signing_helper`), or reach EC2 IMDSv2 reliably, even though `crates/space-s3/src/login.rs` already attempts to diagnose those logins and `kleya-node-aws` enables the full chain.

On long-running macOS workstations, interactive `aws sso login` and `aws login` sessions expire after 1 to 12 hours, stalling background Space flushes and multi-hour orchestrations unless the host uses an auto-refreshing `credential_process` (such as IAM Roles Anywhere backed by macOS Keychain or a hardware token) or refreshes credentials without losing mounts. On remote Nodes that do not share an AWS EC2 instance profile, `AttachSubkeys.s3_credentials` (`ScopedS3Credentials`) is plumbed through `space-core` and `space-daemon`, yet `kleya-cli` always sends `None` and `S3ObjectStore` builds a frozen static client that cannot rotate expiring STS tokens without unmounting the Space.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | Add `S3_CREDENTIALS_BYTES_MAX` and `S3_SOURCE_PROFILES_MAX` named limits; document `s3_credentials_source` on `SpaceConfig` and `RefreshS3Credentials` on `ScopedS3Credentials` |
| [`spaces/specs/03-sparse-storage-and-s3.md`](../spaces/specs/03-sparse-storage-and-s3.md) | Add `S3 credential resolution and refresh` covering `aws-config` features, `credential_process` / IAM Roles Anywhere diagnostics, swappable delivered credentials, and `--system-node` boundaries |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Add `Refreshing delivered S3 credentials` under `Key management and SpaceGrant enrollment` defining `RefreshS3Credentials` sealing, AAD, `ASIA*` enforcement, `SpaceConfig.s3_credentials_source` stripping, and zeroization |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Add `kleya space s3-creds refresh`, `--s3-creds` on `mount` and `attach`, `s3_credentials_expires_at` in `status`, `credential_process` in storage diagnostics, `s3-creds` in `Local copies`, and live credential rotation in `kleya-spaced` |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `s3-creds` to Spaces command rows and surface expiring delivered S3 credentials under `access-ends` in `kleya status` |
| [`02-cli-surface.md`](../02-cli-surface.md) | List `s3-creds` under `kleya space` and specify its SIGINT exit code |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Clarify `kleya-spaced` S3 credential resolution in `Responsibilities` and document in `Browser-based login` that `space-s3` (`kleya-spaced`) enables the same native refreshing AWS providers (`aws login`, `aws sso login`, `credential_process`, IMDSv2) as `kleya-node-aws` |
| [`08-testing.md`](../08-testing.md) | Add regression coverage for `space-s3` credential-chain features, `credential_process` diagnostics, live `RefreshS3Credentials` rotation, `ASIA*` checks, and expiry reporting |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | Fold in `SpaceConfig`, `SpaceIpcRequest`, `SpaceIpcResponse`, and `ScopedS3Credentials` updates from [Type changes](#type-changes) |
| [`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) | Fold in `HostStatus` updates from [Type changes](#type-changes) |

User documentation in the same delivery: [`docs/spaces.md`](../../docs/spaces.md) (IAM Roles Anywhere `credential_process` setup on macOS, `[sso-session]` refresh, EC2 IMDSv2, and `kleya space s3-creds refresh`), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/credentials.md`](../../docs/credentials.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

Add to the table in `Identifiers and named limits`:

> | `S3_CREDENTIALS_BYTES_MAX` | `4_096` | Maximum canonical CBOR plaintext size of `ScopedS3Credentials` sealed in `RefreshS3Credentials` |
> | `S3_SOURCE_PROFILES_MAX` | `16` | Maximum `source_profile` hops followed when inspecting an AWS profile for storage diagnostics (`space-s3`) |

### `.specs/spaces/specs/01-domain-model.md` → Entities (Modify)

Current text:

> - **`SpaceConfig`** — local per-Space configuration record (`~/.config/kleya/spaces/<space>.json`, overridable via `KLEYA_SPACES_DIR` and written atomically at mode `0600`) holding `space_name`, `space_id`, `bucket`, `prefix`, optional `endpoint_url` and `region`, `key_store`, optional `key_selector` (required when `key_store == "op"`), `cache_max_gib`, `commit_signing` (`bool`, default `true`), `credential_sources` (`SessionSources`), optional `author_template` (`AuthorIdentity`), optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `host_files` (`HostFilesConfig`) with the tools that keep their files in the mount.

Becomes:

> - **`SpaceConfig`** — local per-Space configuration record (`~/.config/kleya/spaces/<space>.json`, overridable via `KLEYA_SPACES_DIR` and written atomically at mode `0600`) holding `space_name`, `space_id`, `bucket`, `prefix`, optional `endpoint_url` and `region`, `key_store`, optional `key_selector` (required when `key_store == "op"`), `cache_max_gib`, `commit_signing` (`bool`, default `true`), `credential_sources` (`SessionSources`), optional `s3_credentials_source` (`SessionSource`, stripped before sending `SpaceConfig` to a Node), optional `author_template` (`AuthorIdentity`), optional `hydration` (`HydrationPolicy`) with rules for the sources of chunks, and optional `host_files` (`HostFilesConfig`) with the tools that keep their files in the mount.

Current text:

> - **`AttachSubkeys`, `ScopedS3Credentials`, `WorkerLockAuthority`, `WorkerRequest`, & `WorkerResponse`** — derived domain subkey bundle (`SpaceDomainKeys` + `root_public_key` + optional `ScopedS3Credentials`) sealed under `ML-KEM-768` during `AttachGrant` and one-shot `kleya-spaced worker` stdio JSON messages for unmounted `init`, `gc`, `verify-commit`, `recover`, `members`, `revoke`, and `rotate-keys`. The `member` of a `WorkerLockAuthority` is no endpoint: it is `COMMAND_MEMBER_TAG` (the 16 bytes `kleya-root-cmd-1`) and 16 random bytes, so that records of the owner's own commands can be told from those of hosts.

Becomes:

> - **`AttachSubkeys`, `ScopedS3Credentials`, `WorkerLockAuthority`, `WorkerRequest`, & `WorkerResponse`** — derived domain subkey bundle (`SpaceDomainKeys` + `root_public_key` + optional `ScopedS3Credentials`) sealed under `ML-KEM-768` during `AttachGrant` (with `ScopedS3Credentials` also rotated in place via `RefreshS3Credentials`) and one-shot `kleya-spaced worker` stdio JSON messages for unmounted `init`, `gc`, `verify-commit`, `recover`, `members`, `revoke`, and `rotate-keys`. The `member` of a `WorkerLockAuthority` is no endpoint: it is `COMMAND_MEMBER_TAG` (the 16 bytes `kleya-root-cmd-1`) and 16 random bytes, so that records of the owner's own commands can be told from those of hosts.

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` → S3 prefix layout (Add)

Add a new section immediately before `## S3 prefix layout`:

> ## S3 credential resolution and refresh
>
> `space-s3` compiles `aws-config` with `default-https-client`, `sso`, `credentials-process`, `credentials-login`, and `rt-tokio` so standalone `kleya-spaced` binaries resolve the same refreshing AWS credential chain as `kleya-node-aws`:
>
> 1. **Delivered `ScopedS3Credentials`:** When `AttachSubkeys.s3_credentials` or a subsequent `RefreshS3Credentials` IPC request supplies temporary S3 credentials, `S3ObjectStore` serves them through an in-memory swappable credential provider backed by `Zeroizing` storage. Rotating credentials replaces the active credentials atomically without unmounting the Space, cancelling in-flight NFSv3 operations, or dropping `kleya/space/1` peer sessions. When `expires_at` is set and the host clock has reached `expires_at`, `S3ObjectStore` fails requests with `StoreBarrier::LoginExpired` immediately rather than sending expired signatures.
> 2. **Host AWS credential chain:** When no delivered `ScopedS3Credentials` are active, `space-s3` resolves credentials through the AWS SDK chain: process environment, AWS shared config/credentials profiles (supporting `[sso-session]` OIDC refresh, legacy `sso_start_url`, `aws login` via `login_session`, and `credential_process` such as AWS IAM Roles Anywhere `aws_signing_helper`), web identity (`AssumeRoleWithWebIdentity`), container credentials, and EC2 IMDSv2.
>
> **Diagnostics for `credential_process`.** When inspecting the active profile (following `source_profile` up to `S3_SOURCE_PROFILES_MAX` hops), `space-s3` classifies a profile declaring `credential_process` as a credential-process login distinct from SSO, console login, and static profile keys. If the helper exits non-zero, times out, is missing, or returns malformed JSON (for example when a macOS Keychain is locked or an IAM Roles Anywhere client certificate has expired), `space-s3` surfaces `StoreBarrier::NoCredentials` or `StoreBarrier::LoginExpired` naming the profile and telling the operator to check its `credential_process` helper, without echoing secret values or raw helper stdout into diagnostics. Once the helper succeeds again, the next scheduled poll or flush refreshes credentials automatically without unmounting the Space.
>
> **System Node boundary.** `kleya-spaced serve --system-node` never executes a `credential_process` supplied by a controller over IPC; a remote Node uses either its local host workload identity (such as an EC2 IMDSv2 instance profile) or controller-delivered `ScopedS3Credentials`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Key management and `SpaceGrant` enrollment (Add)

Add a subsection at the end of `## Key management and \`SpaceGrant\` enrollment` (before `### What a grant for a Node allows`):

> ### Refreshing delivered S3 credentials
>
> An operator can supply short-lived, prefix-scoped S3 credentials during `kleya space mount --s3-creds` or `kleya space attach --s3-creds` (inside `AttachSubkeys.s3_credentials`) and rotate them on a running Space without re-issuing `SpaceGrant` or dropping mounts via `SpaceIpcRequest::RefreshS3Credentials`.
>
> 1. **Issuance.** `kleya` obtains a temporary `aws` `SessionGrant` from `SpaceConfig.s3_credentials_source` (or a trusted `kleya-auth-s3` plugin in `capabilities.bin_dir` implementing the [two-phase stdio contract](../../11-credentials-and-sso.md#session-provider-contract) invoked with preset `aws`). `kleya` strips `s3_credentials_source` from `SpaceConfig` before sending it to any remote Node. Delivered AWS S3 credentials MUST be a temporary STS triple (`access_key_id` starting with `ASIA`, non-empty `secret_access_key`, non-empty `session_token`, and a future `expires_at` timestamp). Permanent IAM user keys (`AKIA*`) and credentials without a future `expires_at` are refused with `ConfigInvalid` (2) before anything is sealed or sent.
> 2. **Sealing and delivery.** `kleya` queries `SpaceIpcRequest::EnrollInfo` (locally or via `CoreFrame::CapabilityControl` over `kleya/core/1`), verifies the daemon's `endpoint_id` matches the paired `HostBinding`, encodes `ScopedS3Credentials` as canonical CBOR (`<= S3_CREDENTIALS_BYTES_MAX`), derives the wrapping key via `ML-KEM-768` and `blake3::derive_key("kleya-space 2026-12 v1 mlkem768-subkey-wrap", shared_secret)` (as for `AttachGrant`), seals the CBOR under a random 12-byte nonce with `ChaCha20-Poly1305` and associated data `b"kleya-space-s3-creds-v1\0" || space_id_hex || b"\0" || endpoint_id_hex || b"\0" || key_id` (where `key_id` is the 16 raw bytes of the Space's active key generation), and sends `SpaceIpcRequest::RefreshS3Credentials`. `kleyad` forwards the frame verbatim without decrypting the credentials.
> 3. **Verification and zeroization.** `kleya-spaced` requires an active, non-expired `SpaceGrant`, checks `key_id` matches its current generation, decapsulates the ciphertext into `Zeroizing` memory, rejects empty fields or an `expires_at` that is missing or not in the future (`unauthorized`), atomically swaps the credentials in `S3ObjectStore`, and zeroizes the previous credential buffer. On `SpaceGrant` expiry, revocation, unmount, or daemon stop, `kleya-spaced` zeroizes `ScopedS3Credentials` alongside `AttachSubkeys` and replaces its `ML-KEM-768` encapsulation keypair so earlier `RefreshS3Credentials` ciphertexts cannot be replayed.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> ```text
> kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--copy] [--lease-mode strict|optimistic]
>                   [--site <label>]
> kleya space unmount <name> [--force] [--offline] [--discard [--yes]]
> kleya space status <name> [--json]
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
> kleya space ws flush <name> <ws>
> kleya space ws release <name> <ws>
> kleya space ws list <name> [--json]
> kleya space attach <name> --node <handle> (--ws <ws>... | --shared-write [--ws <ws>])
>                    [--mountpoint <path> | --no-mount] [--copy] [--lease-mode strict|optimistic]
>                    [--grant-ttl-hours <hours>] [--site <label>]
> ```

Becomes:

> ```text
> kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--copy] [--lease-mode strict|optimistic]
>                   [--site <label>] [--s3-creds]
> kleya space unmount <name> [--force] [--offline] [--discard [--yes]]
> kleya space status <name> [--json]
> kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover]
> kleya space ws flush <name> <ws>
> kleya space ws release <name> <ws>
> kleya space ws list <name> [--json]
> kleya space attach <name> --node <handle> (--ws <ws>... | --shared-write [--ws <ws>])
>                    [--mountpoint <path> | --no-mount] [--copy] [--lease-mode strict|optimistic]
>                    [--grant-ttl-hours <hours>] [--site <label>] [--s3-creds]
> kleya space s3-creds refresh <name> [--node <handle>]
> ```

Current text:

> **The bucket cannot be used.** An error of the store names one of five reasons (`StoreBarrier`): `the AWS login has expired`, `there are no AWS credentials`, `the clock of this host is wrong`, `the store refuses access`, or `the store cannot be reached`, which also stands for the service that gives the credentials. The first two are followed by what helps. That depends on where `kleya-spaced` has its credentials from: `aws sso login --sso-session NAME` if the profile names an `[sso-session]`, `aws sso login --profile NAME` if it names the start URL itself, `aws login --profile NAME` for a `login_session`, and otherwise the profile, the environment of `kleya-spaced`, the grant or the machine itself. For the machine it names the instance profile, because no login helps on an EC2 instance. A `source_profile` is followed, and its keys win over a login that it names too, as for the SDK. The text never has a token or a request ID. After such an error, the next request reads the login anew, so that the daemon goes on as soon as somebody has logged in.

Becomes:

> **The bucket cannot be used.** An error of the store names one of five reasons (`StoreBarrier`): `the AWS login has expired`, `there are no AWS credentials`, `the clock of this host is wrong`, `the store refuses access`, or `the store cannot be reached`, which also stands for the service that gives the credentials. The first two are followed by what helps. That depends on where `kleya-spaced` has its credentials from: `aws sso login --sso-session NAME` if the profile names an `[sso-session]`, `aws sso login --profile NAME` if it names the start URL itself, `aws login --profile NAME` for a `login_session`, checking the profile's `credential_process` helper (without echoing helper output) when the profile declares `credential_process`, `kleya space s3-creds refresh` when delivered `ScopedS3Credentials` have expired, and otherwise the profile, the environment of `kleya-spaced`, the grant or the machine itself. For the machine it names the instance profile, because no login helps on an EC2 instance. A `source_profile` is followed up to `S3_SOURCE_PROFILES_MAX` hops, and its keys win over a login that it names too, as for the SDK. The text never has a token or a request ID. After such an error, the next request reads the login anew, so that the daemon goes on as soon as somebody has logged in or refreshed credentials.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

Add at the end of `## \`kleya space\` command mapping` (after the paragraph on `--site`):

> **`--s3-creds` and `s3-creds refresh`.** Passing `--s3-creds` to `kleya space mount` or `kleya space attach` mints temporary `ScopedS3Credentials` from `SpaceConfig.s3_credentials_source` (or a trusted `kleya-auth-s3` plugin in `capabilities.bin_dir`) and seals them into `AttachSubkeys.s3_credentials` (see [Refreshing delivered S3 credentials](04-mesh-and-credentials.md#refreshing-delivered-s3-credentials)). `kleya space s3-creds refresh <name> [--node <handle>]` rotates those credentials on an already-attached local or remote daemon via `SpaceIpcRequest::RefreshS3Credentials` without unmounting the Space or replacing its `SpaceGrant`, printing `refreshed s3 credentials for space '<name>' until <RFC 3339>` to stdout. If no `s3_credentials_source` is configured and no `kleya-auth-s3` plugin is installed, both exit `2` (`ConfigInvalid`). When delivered S3 credentials are active, `Status` includes `s3_credentials_expires_at` (Unix seconds), and `kleya space status` prints `s3_creds_until=<RFC 3339>` on the grant line.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Local copies (Modify)

Current text:

> | `ws list`, `verify-commit`, `sign-commit`, `creds`, `artifact list`, `quarantine list`, `quarantine delete` | The same |

Becomes:

> | `ws list`, `verify-commit`, `sign-commit`, `creds`, `s3-creds`, `artifact list`, `quarantine list`, `quarantine delete` | The same |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Add)

Add after the first bullet (`Mounted per-Space daemon (kleya-spaced)`) in `## Daemon lifecycle and unmounted worker mode`:

> - **Live S3 credential rotation (`RefreshS3Credentials`):** Upon receiving `SpaceIpcRequest::RefreshS3Credentials`, `kleya-spaced` requires an active, non-expired `SpaceGrant`, checks `key_id` matches its current generation, decapsulates `sealed_s3_credentials_b64` under its current `ML-KEM-768` keypair with `b"kleya-space-s3-creds-v1\0" || space_id_hex || b"\0" || endpoint_id_hex || b"\0" || key_id` AAD, rejects missing or expired `expires_at` or blank credential fields with `unauthorized`, atomically replaces the active credentials inside `S3ObjectStore` (zeroizing the previous buffer), clears any active `StoreBarrier::LoginExpired` or `StoreBarrier::NoCredentials` barrier so pending flushes and polls resume, and replies `ok`. If the Space is suspended or unattached, `kleya-spaced` replies `unauthorized` without modifying state.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted or copied) |
> | **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--mountpoint PATH \| --no-mount]` | Only if cloud lookup | Local `kleyad` + `kleya-spaced` with bucket access, remote `kleyad` + `kleya-spaced` |

Becomes:

> | **Spaces (local)** | `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|s3-creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon` | No | Local `kleya-spaced` (+ `kleyad` when mounted or copied) |
> | **Spaces (remote attach)** | `kleya space attach SPACE --node HANDLE (--ws WS... \| --shared-write [--ws WS]) [--mountpoint PATH \| --no-mount] [--s3-creds]`, `kleya space s3-creds refresh SPACE --node HANDLE` | Only if cloud lookup | Local `kleyad` + `kleya-spaced` with bucket access, remote `kleyad` + `kleya-spaced` |

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify)

Current text:

> | `access-ends` | The grant of a Space ends in less than `STATUS_END_SECONDS` (7,200), or has ended while the daemon still holds a local store |

Becomes:

> | `access-ends` | The grant of a Space, or its delivered `ScopedS3Credentials`, ends in less than `STATUS_END_SECONDS` (7,200), or has ended while the daemon still holds a local store or active mount. When only delivered S3 credentials are ending, the message names `kleya space s3-creds refresh <space>` (with `--node <handle>` for a Node) |

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

Becomes:

> ```text
> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|s3-creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon> ...
> ```

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

> - `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

Becomes:

> - `kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|s3-creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>` drives local or remote `kleya-spaced`; see [`spaces/specs/06-ipc-and-daemon.md`](spaces/specs/06-ipc-and-daemon.md).

### `.specs/02-cli-surface.md` → SIGINT handling (Modify)

Current text:

> `kleya creds <store|remove|approve>` and `kleya space creds <sync|revoke>` exit `10` after SIGINT, wherever they wait: for a value or an answer, for another command that changes the stored secrets, for the key store of the root key, for a provider program, which ends with all that it has started, for macOS to ask whether `kleya` may read a value, for the worker or for `kleya-spaced`.

Becomes:

> `kleya creds <store|remove|approve>`, `kleya space creds <sync|revoke>`, and `kleya space s3-creds refresh` exit `10` after SIGINT, wherever they wait: for a value or an answer, for another command that changes the stored secrets, for the key store of the root key, for a provider program, which ends with all that it has started, for macOS to ask whether `kleya` may read a value, for the worker or for `kleya-spaced`.

### `.specs/11-credentials-and-sso.md` → Responsibilities (Modify)

Current text:

> `kleya` CLI is the sole process permitted to unlock operator native keyrings (`KeyEnvelope` in macOS Keychain, Windows Credential Manager, or 1Password) and prompt for interactive `stderr` consent during session credential issuance. Headless daemons (`kleyad`, `kleya-noded`, `kleya-spaced`) never read operator keychains or ambient cloud provisioning credentials directly; they receive only scoped, expiring, memory-only grants minted by `kleya` over owner-only `0600` Unix sockets or authenticated `kleya/core/1` sessions. Provisioning credentials stay isolated inside the invoked `kleya-node-<provider>` plugin; `kleya` links only the lightweight `kleya-auth-aws` crate (`aws-sso` + STS `GetCallerIdentity`, zero EC2/SSM/IAM/KMS) for operator session grants.

Becomes:

> `kleya` CLI is the sole process permitted to unlock operator native keyrings (`KeyEnvelope` in macOS Keychain, Windows Credential Manager, or 1Password) and prompt for interactive `stderr` consent during session credential issuance. Headless daemons (`kleyad`, `kleya-noded`, `kleya-spaced`) never read operator keychains or ambient cloud compute provisioning credentials directly; `kleyad` and `kleya-noded` receive only scoped, expiring, memory-only grants minted by `kleya` over owner-only `0600` Unix sockets or authenticated `kleya/core/1` sessions, and `kleya-spaced` receives Space grants and session packets the same way while resolving S3 bucket access from either controller-delivered `ScopedS3Credentials` or its host's AWS SDK credential chain (see [S3 credential resolution and refresh](spaces/specs/03-sparse-storage-and-s3.md#s3-credential-resolution-and-refresh)). Provisioning credentials stay isolated inside the invoked `kleya-node-<provider>` plugin; `kleya` links only the lightweight `kleya-auth-aws` crate (`aws-sso` + STS `GetCallerIdentity`, zero EC2/SSM/IAM/KMS) for operator session grants.

### `.specs/11-credentials-and-sso.md` → Browser-based login (Modify)

Current text:

> Authentication stays outside Kleya for AWS and all future providers (on 2026-05-19 the operator withdrew `kleya sso login` / `logout` / `status`). `kleya-node-aws` enables native `aws login` (`LoginCredentialsProvider`) and `aws sso login` cached sessions through `aws-config`; `kleya-auth-aws` consumes cached IAM Identity Center sessions via `aws-config`'s `sso` feature. Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. The only secrets of the operator that it keeps are the [stored ones](#stored-secrets), which the operator pastes and Kleya neither obtains nor renews.

Becomes:

> Authentication stays outside Kleya for AWS and all future providers (on 2026-05-19 the operator withdrew `kleya sso login` / `logout` / `status`). Both `kleya-node-aws` and `space-s3` (`kleya-spaced`) enable native `aws login` (`LoginCredentialsProvider`), `aws sso login` (including `[sso-session]` OIDC refresh), `credential_process` (such as AWS IAM Roles Anywhere `aws_signing_helper`), and EC2 IMDSv2 through `aws-config`; `kleya-auth-aws` consumes cached IAM Identity Center sessions via `aws-config`'s `sso` feature. Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. The only secrets of the operator that it keeps are the [stored ones](#stored-secrets), which the operator pastes and Kleya neither obtains nor renews.

### `.specs/08-testing.md` → Regression coverage (Add)

Add to the bullet list in `## Regression coverage`:

> - Verify `space-s3` refreshing AWS credentials: confirm standalone `space-daemon` builds enable `aws-config` features `default-https-client`, `sso`, `credentials-process`, and `credentials-login`; test credential-process login detection (direct and through `source_profile` up to `S3_SOURCE_PROFILES_MAX` hops), failure diagnostics without leaking helper output, and automatic recovery once the helper returns valid credentials; exercise `RefreshS3Credentials` against a real loopback `kleya-spaced` confirming live swap without interrupting an active mount or flush, `S3_CREDENTIALS_BYTES_MAX` boundary (`limit - 1`, `limit`, `limit + 1`), AAD domain separation against `AttachSubkeys`, rejection of `AKIA*` permanent keys and expired/missing `expires_at` on `--s3-creds`, zeroization on grant expiry and revocation, and `s3_credentials_expires_at` / `access-ends` reporting in `kleya space status` and `kleya status`.

---

## Type changes

```json
{
  "$comment": "Folds into .specs/spaces/specs/canonical-types.schema.json on merge. Changed: SpaceConfig gains optional s3_credentials_source; SpaceIpcRequest adds refresh-s3-credentials; SpaceIpcResponse status variant gains optional s3_credentials_expires_at; ScopedS3Credentials clarifies expires_at requirement for temporary tokens.",
  "$defs": {
    "SpaceConfig": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_name", "space_id", "bucket", "prefix", "key_store"],
      "properties": {
        "space_name": { "$ref": "#/$defs/SpaceName" },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "bucket": {
          "type": "string",
          "minLength": 1,
          "not": { "pattern": "--xa?-s3$" }
        },
        "prefix": { "type": "string" },
        "endpoint_url": { "type": ["string", "null"], "format": "uri" },
        "region": { "type": ["string", "null"], "minLength": 1 },
        "key_store": {
          "enum": ["macos-keychain", "windows-credential-manager", "op", "file"]
        },
        "key_selector": { "type": ["string", "null"], "minLength": 1 },
        "cache_max_gib": { "type": "integer", "minimum": 1, "maximum": 16384, "default": 20 },
        "commit_signing": { "type": "boolean", "default": true },
        "credential_sources": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionSources"
        },
        "s3_credentials_source": {
          "description": "Optional aws SessionSource used to mint temporary ScopedS3Credentials for --s3-creds and kleya space s3-creds refresh. Stripped before sending SpaceConfig to a Node.",
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionSource" }
          ]
        },
        "author_template": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/AuthorIdentity" }]
        },
        "hydration": { "$ref": "#/$defs/HydrationPolicy" },
        "host_files": { "$ref": "#/$defs/HostFilesConfig" }
      },
      "if": {
        "required": ["key_store"],
        "properties": { "key_store": { "const": "op" } }
      },
      "then": {
        "required": ["key_selector"],
        "properties": {
          "key_selector": { "type": "string", "minLength": 1 }
        }
      }
    },
    "SpaceIpcRequest_refresh_s3_credentials": {
      "description": "Variant added to SpaceIpcRequest oneOf. Rotates in-memory ScopedS3Credentials on an attached daemon without dropping mounts.",
      "type": "object",
      "additionalProperties": false,
      "required": ["ipc_version", "kind", "key_id", "mlkem768_ciphertext_b64", "sealed_s3_credentials_b64"],
      "properties": {
        "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
        "kind": { "const": "refresh-s3-credentials" },
        "key_id": { "$ref": "#/$defs/KeyId" },
        "mlkem768_ciphertext_b64": { "type": "string", "minLength": 1452, "maxLength": 1452 },
        "sealed_s3_credentials_b64": {
          "type": "string",
          "description": "Base64 of 12-byte nonce, up to S3_CREDENTIALS_BYTES_MAX (4,096) bytes of ciphertext, and 16-byte tag.",
          "minLength": 1,
          "maxLength": 5500
        }
      }
    },
    "ScopedS3Credentials": {
      "type": "object",
      "description": "Optional scoped, expiring S3 credentials delivered inside AttachSubkeys or RefreshS3Credentials. When delivered via --s3-creds or RefreshS3Credentials, access_key_id must be a temporary STS key (ASIA*), session_token must be present, and expires_at must be a future Unix timestamp.",
      "additionalProperties": false,
      "required": ["access_key_id", "secret_access_key"],
      "properties": {
        "access_key_id": { "type": "string", "minLength": 1 },
        "secret_access_key": { "type": "string", "minLength": 1 },
        "session_token": { "type": ["string", "null"], "minLength": 1 },
        "expires_at": { "type": ["integer", "null"], "minimum": 0 }
      }
    },
    "SpaceIpcResponse_status": {
      "description": "Full updated status variant in SpaceIpcResponse oneOf. Changed: adds optional s3_credentials_expires_at.",
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "space_name", "space_id", "mounted", "leased_workspaces", "online_peers", "store_retained"],
      "properties": {
        "kind": { "const": "status" },
        "space_name": { "$ref": "#/$defs/SpaceName" },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "mounted": { "type": "boolean" },
        "mountpoint": { "type": ["string", "null"] },
        "leased_workspaces": { "type": "array", "items": { "$ref": "#/$defs/WorkspaceName" } },
        "online_peers": { "type": "integer", "minimum": 0 },
        "store_retained": {
          "type": "boolean",
          "description": "Whether the Space is not attached and its local store is kept."
        },
        "store_dir": {
          "type": "string",
          "minLength": 1,
          "description": "The place of the local store, <dir>/<space>. A daemon of an earlier version does not send it."
        },
        "quarantines": {
          "$ref": "#/$defs/UnrestoredQuarantines",
          "description": "Quarantines of this host that are not restored. Absent while the Space is not attached, and from a daemon of an earlier version."
        },
        "host_files": { "type": "array", "items": { "$ref": "#/$defs/HostFilesStatus" } },
        "durability": {
          "$ref": "#/$defs/DurabilityStatus",
          "description": "Absent if the daemon has had no key for the local store since it started."
        },
        "hydration": {
          "$ref": "#/$defs/HydrationStatus",
          "description": "Absent if the daemon has had no grant since it started."
        },
        "grant": {
          "$ref": "#/$defs/SpaceGrant",
          "description": "The grant that the Space is attached under. Absent if it has ended."
        },
        "s3_credentials_expires_at": {
          "type": "integer",
          "minimum": 0,
          "description": "Unix seconds when delivered ScopedS3Credentials expire. Absent when the daemon uses host ambient/IMDS credentials or no expiry was supplied."
        },
        "copy": {
          "$ref": "#/$defs/LocalCopyStatus",
          "description": "Absent if the Space is not a local copy on this host and no files of one are left."
        },
        "stuck_mount": {
          "type": "string",
          "minLength": 1,
          "description": "What a mount that was removed by force can still make wait, and how to end that. Absent once no program uses that mount."
        },
        "lost_writes": {
          "type": "string",
          "minLength": 1,
          "description": "Says that not all that programs have written before the end of a grant could be stored. Kept until the daemon ends."
        },
        "manifest_missing": {
          "type": "boolean",
          "description": "true if the Space was attached without manifest.sealed and so has the default settings. Absent otherwise."
        }
      }
    }
  }
}
```

```json
{
  "$comment": "Folds into .specs/cli/specs/canonical-types.schema.json on merge. Changed: HostStatus.spaces[] item gains optional s3_credentials_expires_at.",
  "$defs": {
    "HostStatus": {
      "description": "One item of kleya status --json. An absent field is not known.",
      "type": "object",
      "additionalProperties": false,
      "required": ["host", "is_this_host", "state", "problems", "unknown", "spaces"],
      "properties": {
        "host": { "type": "string", "minLength": 1, "description": "The alias or host ID of the Node, or this-host." },
        "host_id": { "type": "string", "minLength": 1, "description": "Absent for this host." },
        "other_names": { "type": "array", "minItems": 1, "items": { "type": "string", "minLength": 1 }, "description": "Further names under which this host has paired the same machine. Absent without any." },
        "is_this_host": { "type": "boolean" },
        "state": { "enum": ["ok", "problem", "unknown"], "description": "problem if there is at least one, or else unknown if anything is unknown." },
        "problems": {
          "type": "array",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "text"],
            "properties": {
              "kind": { "enum": ["disk", "memory", "access-ends", "bucket", "edits", "mount", "revision", "nodes-stopped"] },
              "space": { "$ref": "https://kleya.dev/schemas/spaces-canonical-types.schema.json#/$defs/SpaceName" },
              "text": { "type": "string", "minLength": 1 }
            }
          }
        },
        "unknown": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "What could not be asked, and why." },
        "kleyad_revision": { "type": "string" },
        "health": { "$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/NodeHealth", "description": "Only of this host." },
        "noded_revision": { "type": "string" },
        "spaces": {
          "type": "array",
          "maxItems": 16,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["space"],
            "properties": {
              "space": { "$ref": "https://kleya.dev/schemas/spaces-canonical-types.schema.json#/$defs/SpaceName" },
              "revision": { "type": "string", "description": "Build of its daemon." },
              "running": { "type": "boolean", "description": "Whether its daemon runs." },
              "mounted": { "type": "boolean" },
              "expires_at": { "type": "integer", "minimum": 0, "description": "End of the access, in Unix seconds. Absent without a grant." },
              "s3_credentials_expires_at": { "type": "integer", "minimum": 0, "description": "Unix seconds when delivered ScopedS3Credentials expire. Absent when not delivered." },
              "store_retained": { "type": "boolean", "description": "Whether the host has no access and keeps a local store." },
              "durability": { "$ref": "https://kleya.dev/schemas/spaces-canonical-types.schema.json#/$defs/DurabilityStatus" }
            }
          }
        }
      }
    }
  }
}
```

---

## Implementation notes

1. **Enable `aws-config` credential features in `space-s3`:** Update `crates/space-s3/Cargo.toml:15` from `features = ["rt-tokio"]` to `features = ["default-https-client", "sso", "credentials-process", "credentials-login", "rt-tokio"]`, removing the now-redundant `[dev-dependencies]` override for `aws-config`. Add a build-time or unit test in `space-s3` verifying `credential_process` and `sso` credential loading work in `cargo nextest run -p space-daemon`.
2. **Classify `credential_process` in `space-s3` diagnostics:** Extend `Login` in `crates/space-s3/src/login.rs:56-152` with `Login::CredentialProcess(String)` checked in `of_base` before falling back to `Login::Profile`, and match common credential-process failure strings (`failed to run credential_process`, `credential process`, `invalid JSON`) without echoing helper output.
3. **Swappable credential provider in `S3ObjectStore`:** Replace the fixed `Credentials::new(...)` static provider in `crates/space-s3/src/store.rs:48-58` with a custom `ProvideCredentials` implementation holding `Arc<RwLock<StaticS3Credentials>>` (with `expires_at: Option<u64>`), exposing `S3ObjectStore::rotate_credentials(&self, creds: StaticS3Credentials)` and checking `expires_at` before signing.
4. **Sealing and IPC for `RefreshS3Credentials`:** Add `S3_CREDENTIALS_BYTES_MAX`, `S3_CREDS_AAD_PREFIX = b"kleya-space-s3-creds-v1\0"`, `seal_s3_credentials`, and `open_s3_credentials` in `crates/space-core/src/crypto/attach.rs` (mirroring `seal_attach_subkeys` at lines 102-145). Add `SpaceIpcRequest::RefreshS3Credentials` and `Status.s3_credentials_expires_at` in `crates/space-core/src/model/ipc.rs`, handle the request in `crates/space-daemon/src/service.rs` (calling `store.rotate_credentials(...)` and zeroizing old credentials), and strip `s3_credentials_source` in `crates/kleya-cli/src/space/` before sending `SpaceConfig` to any Node.
5. **CLI wiring and status integration:** Add `--s3-creds` to `SpaceCommand::Mount` and `SpaceCommand::Attach` and add `SpaceCommand::S3Creds` in `crates/kleya-cli/src/clap_args.rs` and `crates/kleya-cli/src/space/`. Reuse the existing `aws` session provider flow in `crates/kleya-cli/src/session.rs` (also resolving `kleya-auth-s3` in `capabilities.bin_dir`), enforce `ASIA*` + `session_token` + future `expires_at`, and surface `s3_credentials_expires_at` in `kleya status` (`crates/kleya-cli/src/status.rs`).
6. **Composition with [`2026-12-26-space_command_output.md`](2026-12-26-space_command_output.md):** That accepted change adds `SpaceConfig.profile` and `ProfileFileCredentialsProvider`. Enabling `credentials-process`, `sso`, `credentials-login`, and `default-https-client` in `space-s3` is required for `ProfileFileCredentialsProvider` to honor IAM Roles Anywhere, `[sso-session]`, and `aws login` profiles in standalone `kleya-spaced` builds; the two changes merge cleanly in either order.

---

## Merge plan

1. Apply each `Proposed changes` block to its canonical page (`spaces/specs/01-domain-model.md`, `spaces/specs/03-sparse-storage-and-s3.md`, `spaces/specs/04-mesh-and-credentials.md`, `spaces/specs/06-ipc-and-daemon.md`, `cli/specs/01-command-tree.md`, `02-cli-surface.md`, `11-credentials-and-sso.md`, and `08-testing.md`) and set each modified page's `**Date:**` to the merge date.
2. Fold the `Type changes` fragments into `.specs/spaces/specs/canonical-types.schema.json` (`SpaceConfig`, `SpaceIpcRequest`, `SpaceIpcResponse`, `ScopedS3Credentials`) and `.specs/cli/specs/canonical-types.schema.json` (`HostStatus`).
3. Update user documentation (`docs/spaces.md`, `docs/cli-reference.md`, `docs/credentials.md`, and `skills/using-kleya/SKILL.md`).
4. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD` to the header.
5. Move this file to `.specs/changes/merged/` and prepend one `../` to each of its relative links (`../spaces/…` becomes `../../spaces/…`, `../../docs/…` becomes `../../../docs/…`).
6. Remove this file from the `### Proposed` list in `.specs/README.md` and add it under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- Enabling `default-https-client`, `sso`, `credentials-process`, and `credentials-login` on `aws-config` in `space-s3` does not violate `deny.toml` or workspace dependency boundaries, because `kleya-node-aws` already compiles those exact `aws-config` 1.x features in `Cargo.lock`.
- Operators who want unattended multi-day macOS access without IAM Identity Center can configure AWS IAM Roles Anywhere with a self-managed external CA trust anchor and `aws_signing_helper` via `credential_process` at zero AWS CA fee.

**Decisions**

- *Compile full refreshing `aws-config` chain into `space-s3`.* **Enable `default-https-client`, `sso`, `credentials-process`, and `credentials-login` directly in `crates/space-s3/Cargo.toml`.** Eliminates the discrepancy where `kleya-node-aws` supports IAM Roles Anywhere and `aws login` while standalone `kleya-spaced` binaries silently drop those providers.
- *Reuse the two-phase `SessionSource` / `kleya-auth-s3` contract instead of linking S3 or STS-AssumeRole SDKs into `kleya-cli`.* **Mint `ScopedS3Credentials` through existing auth adapters and `kleya-auth-s3` plugins.** Preserves the hard workspace invariant that `kleya-cli` links zero compute or S3 SDKs while letting operators plug in STS inline session policies, S3 Access Grants, or IAM Roles Anywhere brokers.
- *Forbid `AKIA*` static keys on `--s3-creds` and `RefreshS3Credentials`.* **Require temporary `ASIA*` STS triples with a future `expires_at`.** Prevents operators from accidentally shipping non-expiring IAM user keys to remote Nodes over IPC.
- *Separate `RefreshS3Credentials` from `AttachGrant`.* **Rotate S3 credentials via a dedicated ML-KEM-768-sealed IPC frame with domain-separated AAD (`kleya-space-s3-creds-v1`).** Keeps active NFSv3 mounts, open file descriptors, and in-flight flushes uninterrupted while preventing cross-protocol ciphertext replay.

**Open questions**

- *Non-AWS S3-compatible stores with `--s3-creds`.* Should `kleya space s3-creds refresh` relax the `ASIA*` prefix check when `SpaceConfig.endpoint_url` is set (for example, to support short-lived Cloudflare R2 or Tigris tokens), while still requiring a future `expires_at`?
- *Automatic background refresh from a controller.* Should a long-running controller daemon optionally invoke `s3_credentials_source` on a timer before `s3_credentials_expires_at`, or should credential refresh stay an explicit CLI / external cron invocation (`kleya space s3-creds refresh`) so `kleyad` stays free of ambient operator credentials?
