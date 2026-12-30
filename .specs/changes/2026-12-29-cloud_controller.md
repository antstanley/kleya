# Change: Persistent cloud controller for unattended Node and Space orchestration

**Status:** Proposed · **Date:** 2026-12-29 · **Owner:** Ant Stanley · **Target:** nodes, cli, core, spaces, bootstrap, configuration, credentials, architecture, testing

Kleya will support provisioning and operating a persistent cloud controller (`kleya launch --role controller`) backed by a least-privilege workload IAM role (`kleya-controller-<region>`, created via `kleya node provider setup aws --controller`). The cloud controller boots with its own IMDSv2 credentials, installs `kleya-node-aws`, separates its user-level controller `kleyad` from the system `kleyad.service` that the operator's workstation pairs with, and runs unattended Node launches, Space orchestrations, and multi-day jobs without laptop uptime or expiring interactive macOS AWS sessions.

---

## Motivation

Running long-lived orchestrations (such as replacing Spot worker Nodes, supervising multi-hour coding agent loops, or maintaining Spaces) from a laptop fails whenever the workstation sleeps, changes networks, or loses its interactive `aws sso login` / `aws login` session. Moving orchestration onto a small always-on cloud instance (such as an on-demand Graviton `t4g.small` or `t4g.micro`) gives the orchestrator continuously rotating IMDSv2 credentials and uninterrupted network availability, while the operator's laptop stays an interactive client via `kleya connect` and `kleya space mount`.

Today Kleya treats every cloud-launched machine strictly as a worker Node: `kleya node provider setup aws` creates only the `kleya-node-<region>` role (limited to `kms:Decrypt` and optional S3 prefixes), `kleya launch` never installs `kleya-node-aws` or separates a user controller runtime from `/run/kleya/kleyad.sock`, and `kleya creds store` / `approve` refuse any host where `/run/kleya/kleyad.sock` exists. Supporting a dedicated controller role closes these gaps without granting worker Nodes launch privileges, without allowing a controller to escalate IAM privileges or spawn another controller, and without automatically copying the workstation's Space root keys or secrets to the cloud.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`00-overview.md`](../00-overview.md) | Qualify single-`kleyad` goal for controllers; add `host_role` and controller `kleya-node-aws` bootstrap to `Scope summary` |
| [`01-domain-model.md`](../01-domain-model.md) | Add `KLEYA_TAG_ROLE = "kleya:role"` to management tags on `Tag` |
| [`02-cli-surface.md`](../02-cli-surface.md) | Add `--role worker\|controller` to `kleya launch`, `--controller` to `kleya node provider setup`, and role display to `kleya list` |
| [`03-configuration.md`](../03-configuration.md) | Add optional top-level `host_role` (`HostRole`: `workstation` \| `controller`), its default, validation, and user runtime directory selection |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Specify controller bootstrap assets (`kleya-node-aws` binary installation and initial `config.toml` with `host_role = "controller"`) in `Template body` and `Override semantics` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Add `--role` handling in `Launch ↔ connect chaining` and controller warning in `Terminate` |
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Permit `kleya creds store` and `approve` on a host configured with `host_role = "controller"` while keeping worker Nodes refused (`Stored secrets` and `Limits and exit codes of stored secrets`) |
| [`architecture-principles.md`](../architecture-principles.md) | Update `Workspace layout`, `Runtime model`, and `Split AWS crates` for `kleya-node-aws` and dual `kleyad` on persistent cloud controllers |
| [`core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md) | Document `host_role = "controller"` user runtime directory selection in `Socket layout and peer security` |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | Add `--controller` and controller-role teardown check to `Provider setup`; clarify controller behavior in `Status of all hosts` |
| [`cli/specs/02-capability-lifecycle.md`](../cli/specs/02-capability-lifecycle.md) | Include `kleya-node-aws` in `release_artifacts` for controller launches in `First-boot digests` |
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Add `supports_controller` and `role` (`NodeRole`) to `Backends` and `enrollment-preflight`, controller launch defaults/tags/bootstrap in `Reference AWS provider (kleya-node-aws)`, `kleya-controller-<region>` IAM role/profile/policy in `AWS resources`, `Ownership`, `Specified state`, `Removing`, and `Permissions of the operator` |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Qualify `On a Node` under `kleya space command mapping` for controller bootstrap `config.toml` |
| [`08-testing.md`](../08-testing.md) | Add regression coverage for `host_role`, controller setup/teardown IAM least-privilege boundaries, controller bootstrap snapshots, `kleya creds` separation, and termination confirmation |
| [`canonical-types.schema.json`](../canonical-types.schema.json) | Fold in `HostRole` and `Config.host_role` from [Type changes](#type-changes) |
| [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) | Fold in `NodeRole`, `NodeBackendInfo`, `NodeLaunchSpec`, `ProviderNode`, `SetupSpec`, and `NodeProviderRequest` (`enrollment-preflight`) updates from [Type changes](#type-changes) |

User documentation in the same delivery: [`docs/nodes.md`](../../docs/nodes.md) (section "Persistent cloud controller"), [`docs/aws-setup.md`](../../docs/aws-setup.md) (`--controller` resources and IAM policy), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links inside quoted blocks resolve from the canonical page they merge into.

### `.specs/00-overview.md` → Goals (Modify)

Current text:

> 1. Own one durable `iroh` 1.7 `Endpoint` and post-quantum host identity per machine inside a minimal, cloud-SDK-free `kleyad` daemon.

Becomes:

> 1. Own one durable `iroh` 1.7 `Endpoint` and post-quantum host identity per `kleyad` instance inside a minimal, cloud-SDK-free daemon (one per workstation or worker Node; persistent cloud controllers run an isolated user-level `kleyad` for worker orchestration beside the system `kleyad.service` paired to the operator's workstation).

### `.specs/00-overview.md` → Scope summary (Modify)

Current text:

> | Configuration | TOML / YAML / JSON / JSONC | Provider-neutral `Config` (`default_provider`, `default_library`, `capabilities`, `credentials`, opaque `providers`) validated identically across formats |
> | Bootstrap | Embedded AL2023 Node script + `kleya-bootstrap-assets` rendered inside `kleya-node-aws` | Installs `/opt/kleya/bin/{kleyad,kleya-noded,kleya}`, optional `kleya-enroll-aws`, optional `kleya-spaced` + `nfs-utils`, Ghostty terminfo, masks OpenSSH |

Becomes:

> | Configuration | TOML / YAML / JSON / JSONC | Provider-neutral `Config` (`host_role`, `default_provider`, `default_library`, `capabilities`, `spaces`, `credentials`, opaque `providers`) validated identically across formats |
> | Bootstrap | Embedded AL2023 Node script + `kleya-bootstrap-assets` rendered inside `kleya-node-aws` | Installs `/opt/kleya/bin/{kleyad,kleya-noded,kleya}`, optional `kleya-enroll-aws`, optional `kleya-spaced` + `nfs-utils`, optional `kleya-node-aws` + `host_role = "controller"` config on `--role controller`, Ghostty terminfo, masks OpenSSH |

### `.specs/01-domain-model.md` → Entities (Modify)

Current text:

> - `KLEYA_TAG_NAME = "Name"` — human handle
> - `KLEYA_TAG_MANAGED = "kleya:managed"` — value `"true"` for instances Kleya owns
> - `KLEYA_TAG_TRANSPORT = "kleya:transport"` — value `"iroh"` for Kleya Nodes

Becomes:

> - `KLEYA_TAG_NAME = "Name"` — human handle
> - `KLEYA_TAG_MANAGED = "kleya:managed"` — value `"true"` for instances Kleya owns
> - `KLEYA_TAG_TRANSPORT = "kleya:transport"` — value `"iroh"` for Kleya Nodes
> - `KLEYA_TAG_ROLE = "kleya:role"` — `"worker"` or `"controller"`; an instance without this tag counts as `"worker"`

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

> ```text
> kleya launch [--provider NAME] [--backend NAME] [--name NAME] [--instance-type TYPE] [--disk GIB]
>              [--market spot|on-demand] [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap]
>              [--enrollment secret|fingerprint] [--machine FILE] [--library LIBRARY | --no-library]
>              [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]
>              [--lease-mode strict|optimistic] [--site LABEL]] [--connect] [--preset NAME[=VARIABLE]]...
> kleya list [--provider NAME] [--json]
> kleya status [HANDLE...] [--json]
> kleya connect HANDLE [--provider NAME] [--memory SIZE] [--ignore-readiness] [--preset NAME[=VARIABLE]]...
> kleya terminate HANDLE [--provider NAME] [--yes] [--discard-unflushed]
> kleya node provider <list [--json] | enable <provider> | disable <provider> | update [<provider>]>
> kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
>              [--space-access BUCKET/PREFIX]... [--account ID] [--dry-run] [--yes] [--json]
> ```

Becomes:

> ```text
> kleya launch [--provider NAME] [--backend NAME] [--role worker|controller] [--name NAME]
>              [--instance-type TYPE] [--disk GIB] [--market spot|on-demand] [--dry-run]
>              [--wait-bootstrap] [--no-wait-bootstrap] [--enrollment secret|fingerprint]
>              [--machine FILE] [--library LIBRARY | --no-library] [--remote-job FILE]
>              [--space SPACE [--ws WS] [--shared-write] [--lease-mode strict|optimistic]
>              [--site LABEL]] [--connect] [--preset NAME[=VARIABLE]]...
> kleya list [--provider NAME] [--json]
> kleya status [HANDLE...] [--json]
> kleya connect HANDLE [--provider NAME] [--memory SIZE] [--ignore-readiness] [--preset NAME[=VARIABLE]]...
> kleya terminate HANDLE [--provider NAME] [--yes] [--discard-unflushed]
> kleya node provider <list [--json] | enable <provider> | disable <provider> | update [<provider>]>
> kleya node provider setup <provider> [--backend NAME]... [--controller] [--space NAME]...
>              [--space-region R] [--space-access BUCKET/PREFIX]... [--account ID]
>              [--dry-run] [--yes] [--json]
> ```

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate` (Modify)

Current text:

> - `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`), waits for `Running`, enrolls over `kleya/core/1` via `kleyad`, optionally attaches a Space (`--space SPACE`), applies `--machine`, runs `--remote-job`, and opens a `kleya/node/1` shell on `--connect`. `--backend` names a [backend of the provider](nodes/specs/05-compute-provider-plugins.md#backends); without it the plugin uses its configured one. One that the plugin does not have is `ConfigInvalid` (2), and nothing is started. `kleya-node-aws` has only `ec2`. `--enrollment` defaults to the first mode of the backend, `secret` on EC2; `--enrollment fingerprint` avoids cloud secret delivery setup. Without `--shared-write`, the grant is limited to `--ws`, which defaults to `main`. `--shared-write` without `--space` is a usage error. `kleya node harness --space` takes the same `[--ws WS] [--shared-write]` with the same default, and [keeps a live grant](spaces/specs/04-mesh-and-credentials.md#what-a-grant-for-a-node-allows) that covers it. See [`06-launch-and-connect.md`](06-launch-and-connect.md) and [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md).
> - `kleya launch` refuses a `--name` that a Node on this host or at the provider already has, with `ConfigInvalid` (2) and before it starts a Node. See [Names of Nodes](06-launch-and-connect.md#names-of-nodes).
> - `kleya list [--provider NAME] [--json]` lists managed `ProviderNode` records of all backends from the selected compute plugin: ID, name, state, backend, size, market, scope, start and, if the provider ends the Node by itself, its end, with `-` for what is not known. `summary` is only in `--json`. A Node without a name at the provider gets the one of its local `HostBinding`. stderr names each backend that could not be read.

Becomes:

> - `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`), waits for `Running`, enrolls over `kleya/core/1` via `kleyad`, optionally attaches a Space (`--space SPACE`), applies `--machine`, runs `--remote-job`, and opens a `kleya/node/1` shell on `--connect`. `--role` selects `worker` (default) or `controller`; a backend that does not support `controller` refuses it with `ConfigInvalid` (2). `--backend` names a [backend of the provider](nodes/specs/05-compute-provider-plugins.md#backends); without it the plugin uses its configured one. One that the plugin does not have is `ConfigInvalid` (2), and nothing is started. `kleya-node-aws` has only `ec2`. `--enrollment` defaults to the first mode of the backend, `secret` on EC2; `--enrollment fingerprint` avoids cloud secret delivery setup. Without `--shared-write`, the grant is limited to `--ws`, which defaults to `main`. `--shared-write` without `--space` is a usage error. `kleya node harness --space` takes the same `[--ws WS] [--shared-write]` with the same default, and [keeps a live grant](spaces/specs/04-mesh-and-credentials.md#what-a-grant-for-a-node-allows) that covers it. See [`06-launch-and-connect.md`](06-launch-and-connect.md) and [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md).
> - `kleya launch` refuses a `--name` that a Node on this host or at the provider already has, with `ConfigInvalid` (2) and before it starts a Node. See [Names of Nodes](06-launch-and-connect.md#names-of-nodes).
> - `kleya list [--provider NAME] [--json]` lists managed `ProviderNode` records of all backends from the selected compute plugin: ID, name, role (`worker` or `controller`), state, backend, size, market, scope, start and, if the provider ends the Node by itself, its end, with `-` for what is not known. `summary` is only in `--json`. A Node without a name at the provider gets the one of its local `HostBinding`. stderr names each backend that could not be read.

### `.specs/03-configuration.md` → Canonical schema (Modify)

Current text:

> ```toml
> # Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
> # Omit when using only bare-metal/macOS Nodes or Spaces without cloud compute.
> default_provider = "aws"
>
> # Optional Library that `kleya launch` attaches unless `--library` or `--no-library` is given.
> default_library = "team"
> ```

Becomes:

> ```toml
> # Role of this host when running `kleya`: "workstation" (default) or "controller"
> # (for a persistent cloud controller that also runs system kleyad.service for operator access).
> host_role = "workstation"
>
> # Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
> # Omit when using only bare-metal/macOS Nodes or Spaces without cloud compute.
> default_provider = "aws"
>
> # Optional Library that `kleya launch` attaches unless `--library` or `--no-library` is given.
> default_library = "team"
> ```

Current text:

> Top-level `kleya-core::config::Config` enforces `#[serde(deny_unknown_fields)]` on `default_provider`, `default_library`, `capabilities`, `spaces`, `credentials`, and `providers`, while keeping each `[providers.<name>]` entry an opaque map validated by `kleya-node-<name>` so adding Hetzner, GCP, or Docker compute providers never requires modifying `kleya-core`.

Becomes:

> Top-level `kleya-core::config::Config` enforces `#[serde(deny_unknown_fields)]` on `host_role`, `default_provider`, `default_library`, `capabilities`, `spaces`, `credentials`, and `providers`, while keeping each `[providers.<name>]` entry an opaque map validated by `kleya-node-<name>` so adding Hetzner, GCP, or Docker compute providers never requires modifying `kleya-core`.

### `.specs/03-configuration.md` → Built-in defaults (Modify)

Current text:

> | `default_provider` | `None` | Optional default `kleya-node-<name>` plugin for `launch` / `list` / `terminate` |

Becomes:

> | `host_role` | `"workstation"` | `"workstation"` or `"controller"`. On a cloud controller host where `/run/kleya/kleyad.sock` serves the operator's workstation, `"controller"` directs `kleya` to its own user runtime directory (unless `KLEYA_RUNTIME_DIR` is set) and permits `kleya creds store` and `approve` |
> | `default_provider` | `None` | Optional default `kleya-node-<name>` plugin for `launch` / `list` / `terminate` |

### `.specs/03-configuration.md` → Validation (Modify)

Current text:

> - `default_provider`, when present, validates as a `PluginName` (`^[a-z][a-z0-9-]{0,31}$`).

Becomes:

> - `host_role` validates as `HostRole` (`"workstation"` or `"controller"`).
> - `default_provider`, when present, validates as a `PluginName` (`^[a-z][a-z0-9-]{0,31}$`).

### `.specs/05-bootstrap-rendering.md` → Template body (Add)

Add at the end of `## Template body` (before `### Node.js`):

> **Controller bootstrap (`role = "controller"`).** When `NodeLaunchSpec.role == "controller"`, the bootstrap script additionally installs the verified `kleya-node-<provider>` plugin binary into `/opt/kleya/bin/` (for AWS EC2, `/opt/kleya/bin/kleya-node-aws` from `release_artifacts`, checked with `sha256sum -c`) and writes `/home/ec2-user/.config/kleya/config.toml` (`0600`, owned by `ec2-user`) containing only public settings: `host_role = "controller"`, `default_provider = "aws"`, and `[providers.aws]` with `region` and pinned `account_id`. The system units (`kleyad.service` on `/run/kleya/kleyad.sock`, `kleya-noded.service`, and `kleya-spaced@.service`) stay isolated from the user-level controller `kleyad` (in `$XDG_RUNTIME_DIR/kleya` or `~/.config/kleya/run`) that `kleya` auto-starts when orchestrating worker Nodes from that host. Bootstrap never writes Space root keys (`KeyEnvelope`), stored secrets, or static AWS credentials onto the controller.

### `.specs/05-bootstrap-rendering.md` → Override semantics (Modify)

Current text:

> `kleya-node-aws` installs the matching Linux binaries (`kleyad`, `kleya-noded`, `kleya`, optional `kleya-enroll-aws`, optional `kleya-spaced`) from the URLs of the launch request, which are those of [the release of `kleya`](cli/specs/02-capability-lifecycle.md#first-boot-digests) or `https://` or `s3://` URLs from `[providers.aws.artifacts]` (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against the digests that came with them (all post-boot updates and `kleya cap` installs verify `blake3.sum` via `kleyad`), masks OpenSSH daemon/socket units, and enables `kleyad.service` and `kleya-noded.service` without blocking `cloud-final`.

Becomes:

> `kleya-node-aws` installs the matching Linux binaries (`kleyad`, `kleya-noded`, `kleya`, optional `kleya-enroll-aws`, optional `kleya-spaced`, and `kleya-node-aws` when `role = "controller"`) from the URLs of the launch request, which are those of [the release of `kleya`](cli/specs/02-capability-lifecycle.md#first-boot-digests) or `https://` or `s3://` URLs from `[providers.aws.artifacts]` (`s3://` requires `--enrollment secret`), verifies them on first boot with Amazon Linux's built-in `sha256sum -c` against the digests that came with them (all post-boot updates and `kleya cap` installs verify `blake3.sum` via `kleyad`), masks OpenSSH daemon/socket units, and enables `kleyad.service` and `kleya-noded.service` without blocking `cloud-final`.

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Add)

Add at the end of `## Launch ↔ connect chaining`:

> `--role controller` provisions a persistent cloud controller rather than an ephemeral worker Node. `kleya` forwards `role = "controller"` in `NodeLaunchSpec` and refuses `--role controller` with `ConfigInvalid` (2) before launching if the settled backend reports `supports_controller == false`. A controller launch never copies the workstation's Space root `KeyEnvelope`, stored secrets, or approvals onto the new host; the operator connects via `kleya connect <name>` (or attaches a Space via `kleya space attach <space> --node <name> ... --grant-ttl-hours`) to initialize or manage controller-side workflows.

### `.specs/06-launch-and-connect.md` → Terminate (Modify)

Current text:

>    ```text
>    terminate 'dev' (i-0123456789abcdef0)? [y/N]
>    terminate 'dev' (i-0123456789abcdef0), given as 'box'? [y/N]
>    terminate i-0123456789abcdef0, which has no name? [y/N]
>    ```

Becomes:

>    ```text
>    terminate 'dev' (i-0123456789abcdef0)? [y/N]
>    terminate 'dev' (i-0123456789abcdef0), given as 'box'? [y/N]
>    terminate i-0123456789abcdef0, which has no name? [y/N]
>    ```
>
>    When the provider reports `role == "controller"` and the instance has not ended, the prompt names the role and warns that worker Nodes paired to it will lose their controller:
>
>    ```text
>    terminate controller 'ops' (i-0123456789abcdef0)? Worker Nodes paired to it will lose their controller. [y/N]
>    ```

### `.specs/11-credentials-and-sso.md` → Stored secrets (Modify)

Current text:

> On a Node, `store` is refused (`2`), because the secret would stay on the disk there. A Node is a machine whose runtime directory is `/run/kleya`, or on which `/run/kleya/kleyad.sock` exists, or is hidden from this user, while `KLEYA_RUNTIME_DIR` is not set.

Becomes:

> On a worker Node, `store` and `approve` are refused (`2`), because the secret would stay on the disk there. A host counts as a worker Node when its runtime directory is `/run/kleya`, or when `/run/kleya/kleyad.sock` exists (or is hidden from this user) while `KLEYA_RUNTIME_DIR` is not set and `Config.host_role` is not `"controller"`. On a persistent cloud controller configured with `host_role = "controller"` (written by controller bootstrap to `~/.config/kleya/config.toml`, a path `RemoteMachine` refuses to write), `kleya` selects the user runtime directory rather than `/run/kleya` and permits `store` and `approve`, printing a warning on stderr that values on Linux are stored unencrypted at mode `0600`.

### `.specs/11-credentials-and-sso.md` → Limits and exit codes of stored secrets (Modify)

Current text:

> | `approve` on a Node, for a name that is not stored or that a plugin or binding supplies, or without a name; `--hours` outside its range or with `--end`; a secret that was stored again or removed, or a clock that was set back or passed the end, while the question of `approve` waited | `2` |
> | A name without a source; a name, variable or value that is not allowed; two secrets for one variable or two logins; a grant that has ended; more than a limit allows; `store` on a Node; `kleya launch --preset` without a job and a shell | `2` |

Becomes:

> | `approve` on a worker Node, for a name that is not stored or that a plugin or binding supplies, or without a name; `--hours` outside its range or with `--end`; a secret that was stored again or removed, or a clock that was set back or passed the end, while the question of `approve` waited | `2` |
> | A name without a source; a name, variable or value that is not allowed; two secrets for one variable or two logins; a grant that has ended; more than a limit allows; `store` on a worker Node; `kleya launch --preset` without a job and a shell | `2` |

### `.specs/architecture-principles.md` → Workspace layout (Modify)

Current text:

> Remote Linux Nodes install `kleyad` plus only the enabled capability binaries (`kleya-noded`, optional `kleya-spaced`) and optional `kleya-enroll-aws` (on AWS EC2 `--enrollment secret` Nodes only); operator workstations install `kleya`, `kleyad`, any locally enabled capabilities (`kleya-spaced`), and any desired compute provider plugins (`kleya-node-aws`) without installing `kleya-noded` or `kleya-enroll-aws`.

Becomes:

> Remote Linux Nodes install `kleyad` plus only the enabled capability binaries (`kleya-noded`, optional `kleya-spaced`), optional `kleya-enroll-aws` (on AWS EC2 `--enrollment secret` Nodes only), and `kleya-node-<provider>` (such as `kleya-node-aws`) on persistent cloud controllers (`--role controller`); operator workstations install `kleya`, `kleyad`, any locally enabled capabilities (`kleya-spaced`), and any desired compute provider plugins (`kleya-node-aws`) without installing `kleya-noded` or `kleya-enroll-aws`.

### `.specs/architecture-principles.md` → Runtime model (Modify)

Current text:

> - **Core daemon (`kleyad`) and capability bus.** One headless, cloud-SDK-free `kleyad` daemon owns the per-host `iroh` 1.7 `Endpoint` on both operator workstations (auto-started on demand by `kleya`) and remote Nodes (run as `kleyad.service` under systemd).

Becomes:

> - **Core daemon (`kleyad`) and capability bus.** One headless, cloud-SDK-free `kleyad` daemon owns the per-host `iroh` 1.7 `Endpoint` on both operator workstations (auto-started on demand by `kleya`) and remote worker Nodes (run as `kleyad.service` under systemd). On a persistent cloud controller (`host_role = "controller"`), a separate user-level `kleyad` (in the user runtime directory) orchestrates worker Nodes independently of the system `kleyad.service` on `/run/kleya/kleyad.sock` that the operator's workstation pairs with.

### `.specs/architecture-principles.md` → Split AWS crates (`kleya-auth-aws`, `kleya-node-aws`, `kleya-enroll-aws`) (Modify)

Current text:

> - **`kleya-node-aws`** (standalone `node-provider/v1` binary owning `ec2.rs`, `ec2/service.rs`, `mapping.rs`, `client.rs`, AL2023 bootstrap rendering, controller KMS preflight/seal, and Floci tests; installed on operator workstations only).

Becomes:

> - **`kleya-node-aws`** (standalone `node-provider/v1` binary owning `ec2.rs`, `ec2/service.rs`, `mapping.rs`, `client.rs`, AL2023 bootstrap rendering, controller KMS preflight/seal, and Floci tests; installed on operator workstations and persistent cloud controllers).

### `.specs/core/specs/03-capability-bus-ipc.md` → Socket layout and peer security (Modify)

Current text:

> - **Runtime directory resolution:** `$XDG_RUNTIME_DIR/kleya/` when set and owner-only (`0700`), otherwise `~/.config/kleya/run/` (or `/run/kleya/` on Linux Nodes running `kleyad.service`). If the resolved socket path exceeds the platform `SUN_LEN` bound (103 bytes on macOS, 107 bytes on Linux), fall back automatically to `/tmp/kleya-<uid>/` created with mode `0700` and verified owner UID (never following symlinks).

Becomes:

> - **Runtime directory resolution:** `$XDG_RUNTIME_DIR/kleya/` when set and owner-only (`0700`), otherwise `~/.config/kleya/run/` (or `/run/kleya/` on Linux worker Nodes running `kleyad.service`; on a persistent cloud controller configured with `Config.host_role == "controller"`, `kleya` selects the user runtime directory even when `/run/kleya/kleyad.sock` exists for `kleyad.service`, unless `KLEYA_RUNTIME_DIR` is explicitly set). If the resolved socket path exceeds the platform `SUN_LEN` bound (103 bytes on macOS, 107 bytes on Linux), fall back automatically to `/tmp/kleya-<uid>/` created with mode `0700` and verified owner UID (never following symlinks).

### `.specs/cli/specs/01-command-tree.md` → Provider setup (Modify)

Current text:

> ```text
> kleya node provider setup <provider> [--backend NAME]... [--space NAME]... [--space-region R]
>                                      [--space-access BUCKET/PREFIX]... [--account ID]
>                                      [--dry-run] [--yes] [--json]
> kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]...
>                                      [--delete-space-bucket NAME] [--delete-enrollment-key]
>                                      [--account ID] [--dry-run] [--yes] [--json]
> ```

Becomes:

> ```text
> kleya node provider setup <provider> [--backend NAME]... [--controller] [--space NAME]...
>                                      [--space-region R] [--space-access BUCKET/PREFIX]...
>                                      [--account ID] [--dry-run] [--yes] [--json]
> kleya node provider teardown <provider> [--space-access BUCKET/PREFIX]...
>                                      [--delete-space-bucket NAME] [--delete-enrollment-key]
>                                      [--account ID] [--dry-run] [--yes] [--json]
> ```
>
> `--controller` adds the least-privilege workload identity resources that a persistent cloud controller needs to launch, list, and terminate worker Nodes in this account and region without static credentials.

Current text:

> It does the same for an instance that kleya did not start, if that uses the role of the Nodes.

Becomes:

> It does the same for an instance that kleya did not start, if that uses the worker or controller role of the Nodes.

### `.specs/cli/specs/01-command-tree.md` → Status of all hosts (Modify)

Current text:

> On a Node, which has paired nobody, it shows that Node itself.

Becomes:

> On a worker Node, which has paired nobody, it shows that Node itself; on a persistent cloud controller (`host_role = "controller"`), it shows the controller and every worker Node paired to its user-level `kleyad`.

Current text:

> A shell on a Node that lacks `KLEYA_RUNTIME_DIR` finds no daemons; an `unknown` line then says how to set it.

Becomes:

> A shell on a worker Node that lacks `KLEYA_RUNTIME_DIR` finds no daemons; an `unknown` line then says how to set it (on a persistent cloud controller with `host_role = "controller"`, `kleya` uses its user runtime directory without `KLEYA_RUNTIME_DIR`; setting `KLEYA_RUNTIME_DIR=/run/kleya` inspects the system `kleyad.service` instead).

### `.specs/cli/specs/02-capability-lifecycle.md` → First-boot digests (Modify)

Current text:

> 3. It takes the entries `<binary>-<target>` for `kleyad`, `kleya-noded`, `kleya`, `kleya-spaced` and `kleya-enroll-aws` on both Linux targets, and passes them as `release_artifacts` in `launch`. Each has the URL `https://dl.kleya.dev/releases/v<version>/<binary>-<target>` and its digest. A missing entry is `Io` (74).

Becomes:

> 3. It takes the entries `<binary>-<target>` for `kleyad`, `kleya-noded`, `kleya`, `kleya-spaced`, `kleya-enroll-aws`, and (when `role == "controller"`) `kleya-node-aws` on both Linux targets, and passes them as `release_artifacts` in `launch`. Each has the URL `https://dl.kleya.dev/releases/v<version>/<binary>-<target>` and its digest. A missing entry is `Io` (74).

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Backends (Modify)

Current text:

> A provider offers one or more backends: ways to run a Node that share an account and credentials. `NodeProviderInfo.backends` lists them (`BACKENDS_MAX`, 8), with the node kind, enrollment modes and markets of each, and how it holds a Space: `mount`, `copy` or `none`. The first enrollment mode is the default. A provider with one kind of machine lists one backend. It lists only what it can launch.

Becomes:

> A provider offers one or more backends: ways to run a Node that share an account and credentials. `NodeProviderInfo.backends` lists them (`BACKENDS_MAX`, 8), with the node kind, enrollment modes, markets, whether it supports `role = "controller"` (`supports_controller`, default `false`), and how it holds a Space: `mount`, `copy` or `none`. The first enrollment mode is the default. A provider with one kind of machine lists one backend. It lists only what it can launch.

Current text:

> For a launch, `kleya` passes `--backend` and `--enrollment` to `enrollment-preflight`, and leaves out what was not given.

Becomes:

> For a launch, `kleya` passes `--backend`, `--enrollment`, and (when `controller`) `role` to `enrollment-preflight`, and leaves out what was not given (omitting `role` means `worker`, preserving wire compatibility with older plugins).

Current text:

> `ProviderNode` says what a Node is: `backend`, `node_kind`, `instance_type`, `market`, `started_at`, and `expires_at` if the provider will end it by itself. Both times are RFC 3339. `kleya list` prints them. `kleya` stores the `node_kind` of the reply in `HostBinding` and never infers it.

Becomes:

> `ProviderNode` says what a Node is: `backend`, `node_kind`, `role` (`NodeRole`: `worker` or `controller`, default `worker`), `instance_type`, `market`, `started_at`, and `expires_at` if the provider will end it by itself. Both times are RFC 3339. `kleya list` prints them. `kleya` stores the `node_kind` of the reply in `HostBinding` and never infers it.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Reference AWS provider (`kleya-node-aws`) (Modify)

Current text:

> `crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed only on workstations that provision AWS Nodes:

Becomes:

> `crates/kleya-node-aws` compiles the AWS EC2/SSM/IAM/KMS/STS compute adapter into a standalone binary (`kleya-node-aws`) installed on operator workstations and persistent cloud controllers that provision AWS Nodes:

Current text:

> - **Backends:** `ec2` is the only one. Its node kind is `aws-ec2`, its enrollment modes are `secret` and `fingerprint`, its markets `spot` and `on-demand`, and it mounts Spaces. The code of each backend is behind the trait `ComputeBackend`.

Becomes:

> - **Backends:** `ec2` is the only one. Its node kind is `aws-ec2`, its enrollment modes are `secret` and `fingerprint`, its markets `spot` and `on-demand`, `supports_controller` is `true`, and it mounts Spaces. The code of each backend is behind the trait `ComputeBackend`.

Current text:

> - **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `backend` (default `ec2`), `instance_type` (default `m8g.xlarge`), `market` (`spot` / `on-demand`, default `spot`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, default `one-time`, refused in a configuration whose `market` is `on-demand`; `--market on-demand` sets it aside for one launch), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), `install_ghostty_terminfo` (`true`), and `account_id`, which pins the account: every command refuses another one before it asks AWS for anything else. `enrollment_key_arn` and `instance_profile_arn`, both or neither, name resources that kleya did not make, for accounts in which an administrator creates them. Without them, the plugin uses those of [setup](#aws-resources). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, profiles, env vars) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.

Becomes:

> - **Provider configuration (`[providers.aws]`):** Reads `region` (default `eu-west-1`), `profile`, `backend` (default `ec2`), `instance_type` (default `m8g.xlarge`), `controller_instance_type` (default `t4g.small`), `market` (`spot` / `on-demand`, default `spot`), `disk_gib` (default 100), `spot_type` (`one-time` / `persistent`, default `one-time`, refused in a configuration whose `market` is `on-demand`; `--market on-demand` sets it aside for one launch), `ami_alias` (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`), `install_ghostty_terminfo` (`true`), and `account_id`, which pins the account: every command refuses another one before it asks AWS for anything else. `enrollment_key_arn` and `instance_profile_arn`, both or neither, name worker resources that kleya did not make, for accounts in which an administrator creates them; `controller_profile_arn` optionally names an administrator-created instance profile for `--role controller` (requiring `enrollment_key_arn` when set). Without them, the plugin uses those of [setup](#aws-resources). Resolves AWS credentials through the operator's normal AWS SDK chain (`aws login`, `aws sso login`, `credential_process`, profiles, env vars, IMDSv2) inside `kleya-node-aws` — never shared with `kleya-auth-aws` session grants.
> - **Controller launches (`role = "controller"`):** When `NodeLaunchSpec.role == "controller"`, `kleya-node-aws` defaults `instance_type` to `controller_instance_type` (`t4g.small`) and `market` to `on-demand` (when `--market spot` is explicitly given, stderr warns that spot reclamation stops running orchestrations), verifies the `kleya-controller-<region>` role and instance profile (or `controller_profile_arn`) carrying `kleya:managed=true`, `kleya:setup=v1`, `kleya:region=<region>`, and `kleya:role=controller` tags before launch, tags the instance, volumes, network interface, and any spot request with `kleya:role=controller`, installs `/opt/kleya/bin/kleya-node-aws` from `release_artifacts`, and writes `/home/ec2-user/.config/kleya/config.toml` (`0600`) with `host_role = "controller"`, `default_provider = "aws"`, and pinned `region` + `account_id`. If the controller role or profile is missing, `enrollment-preflight` answers `config-invalid` naming `kleya node provider setup aws --controller`.

Current text:

> - **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret` and `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`), masks OpenSSH units, installs the [sudo rule](../../05-bootstrap-rendering.md#restart-rule) with which `kleyad` restarts capability units, and implements `enrollment-preflight` (STS 12-digit account check, and for `secret` also IAM single-role instance profile check, KMS symmetric key check) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).

Becomes:

> - **Bootstrap & secret enrollment:** Embeds the AL2023 Node bootstrap script installing `/opt/kleya/bin/{kleyad,kleya-noded,kleya}` (plus `kleya-enroll-aws` for `--enrollment secret`, `kleya-spaced` + `nfs-utils` when `"spaces"` is in `enabled_capabilities`, and `kleya-node-aws` + initial `host_role = "controller"` config for `role = "controller"`), masks OpenSSH units, installs the [sudo rule](../../05-bootstrap-rendering.md#restart-rule) with which `kleyad` restarts capability units, and implements `enrollment-preflight` (STS 12-digit account check, and for `secret` also IAM single-role instance profile check — `kleya-controller-<region>` when `role == "controller"`, otherwise `kleya-node-<region>` — and KMS symmetric key check) and `enrollment-seal` (KMS `Encrypt` bound to `ec2:SourceInstanceArn` encryption context).

### `.specs/nodes/specs/05-compute-provider-plugins.md` → AWS resources (Modify)

Current text:

> | `space-bucket` | S3 bucket, with `--space` | `kleya-spaces-<region>-<hash>` |
> | `kleya-space-<grant>` | Inline policy on that role, for each `--space` and `--space-access` | `kleya-space-<grant>` |

Becomes:

> | `space-bucket` | S3 bucket, with `--space` | `kleya-spaces-<region>-<hash>` |
> | `kleya-space-<grant>` | Inline policy on `kleya-node-<region>` (and on `kleya-controller-<region>` when `--controller` is set or that role exists), for each `--space` and `--space-access` | `kleya-space-<grant>` |
> | `controller-role` | IAM role, trusted by EC2, with `--controller` | `kleya-controller-<region>` |
> | `controller-enroll-policy` | Inline `kleya-enroll` policy on `kleya-controller-<region>`, with `--controller` | `kleya-enroll` |
> | `controller-launch-policy` | Inline policy on `kleya-controller-<region>` granting worker launch/list/terminate permissions, with `--controller` | `kleya-controller-launch` |
> | `controller-profile` | Instance profile with `kleya-controller-<region>` alone, with `--controller` | `kleya-controller-<region>` |

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Ownership (Modify)

Current text:

> Every resource that can carry tags gets `kleya:managed=true`, `kleya:setup=v1` and `kleya:region=<region>`, in the call that creates it, so an interruption never leaves a resource whose owner is unknown. An alias and an inline policy carry no tags, and belong to their key and role.

Becomes:

> Every resource that can carry tags gets `kleya:managed=true`, `kleya:setup=v1` and `kleya:region=<region>`, in the call that creates it, so an interruption never leaves a resource whose owner is unknown. The controller role and instance profile (`kleya-controller-<region>`) additionally carry `kleya:role=controller`; a controller resource with the three setup tags but without `kleya:role=controller` is an `update`. An alias and an inline policy carry no tags, and belong to their key and role.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Specified state (Modify)

Current text:

> **What a hostile Node can do.** All Nodes of a region share the role. Each can read, overwrite and delete the stored objects of every Space that the role reaches, also of one that is not attached to it. Without the keys of that Space it cannot read their content or forge a record, but it can make the Space unusable. In the bucket that setup made, the versions remain, because no policy of kleya allows `s3:DeleteObjectVersion` or a change of the bucket. An administrator can restore them for `SPACE_VERSION_DAYS`. For a bucket from elsewhere, the plan says if versioning is off or cannot be read. The role reaches no other AWS service apart from `kms:Decrypt` on envelopes sealed for the calling instance.

Becomes:

> **What a hostile Node can do.** All worker Nodes of a region share `kleya-node-<region>`. Each can read, overwrite and delete the stored objects of every Space that the role reaches, also of one that is not attached to it. Without the keys of that Space it cannot read their content or forge a record, but it can make the Space unusable. In the bucket that setup made, the versions remain, because no policy of kleya allows `s3:DeleteObjectVersion` or a change of the bucket. An administrator can restore them for `SPACE_VERSION_DAYS`. For a bucket from elsewhere, the plan says if versioning is off or cannot be read. `kleya-node-<region>` reaches no other AWS service apart from `kms:Decrypt` on envelopes sealed for the calling instance.
>
> **Controller role (`kleya-controller-<region>`).** Tagged with `kleya:managed=true`, `kleya:setup=v1`, `kleya:region=<region>`, and `kleya:role=controller` (and the matching tags on its instance profile). Its trust policy allows `sts:AssumeRole` for EC2 alone (`ec2.amazonaws.com`, or `ec2.amazonaws.com.cn` in `aws-cn`). Its inline policy `kleya-controller-launch` grants worker launch, list, and terminate permissions in `<region>`, with `iam:PassRole` restricted strictly to `arn:<partition>:iam::<account>:role/kleya-node-<region>` (`iam:PassedToService = "ec2.amazonaws.com"`, or `["ec2.amazonaws.com", "ec2.amazonaws.com.cn"]` in `aws-cn`) and `ec2:TerminateInstances` / `ec2:CancelSpotInstanceRequests` conditioned on `aws:ResourceTag/kleya:managed = "true"` and `StringNotEquals` `aws:ResourceTag/kleya:role = "controller"`:
>
> ```json
> {
>   "Version": "2012-10-17",
>   "Statement": [
>     {
>       "Effect": "Allow",
>       "Action": [
>         "sts:GetCallerIdentity",
>         "ec2:DescribeImages",
>         "ec2:DescribeInstances",
>         "ec2:DescribeVpcs",
>         "ec2:DescribeSubnets",
>         "ec2:DescribeSecurityGroups",
>         "ec2:DescribeSpotInstanceRequests",
>         "ec2:RunInstances",
>         "ec2:CreateSecurityGroup"
>       ],
>       "Resource": "*"
>     },
>     {
>       "Effect": "Allow",
>       "Action": "ec2:CreateTags",
>       "Resource": [
>         "arn:<partition>:ec2:<region>:<account>:instance/*",
>         "arn:<partition>:ec2:<region>:<account>:volume/*",
>         "arn:<partition>:ec2:<region>:<account>:network-interface/*",
>         "arn:<partition>:ec2:<region>:<account>:spot-instances-request/*",
>         "arn:<partition>:ec2:<region>:<account>:security-group/*"
>       ],
>       "Condition": {
>         "StringEquals": { "ec2:CreateAction": ["RunInstances", "CreateSecurityGroup"] }
>       }
>     },
>     {
>       "Effect": "Allow",
>       "Action": ["ec2:TerminateInstances", "ec2:CancelSpotInstanceRequests"],
>       "Resource": "*",
>       "Condition": {
>         "StringEquals": { "aws:ResourceTag/kleya:managed": "true" },
>         "StringNotEquals": { "aws:ResourceTag/kleya:role": "controller" }
>       }
>     },
>     {
>       "Effect": "Allow",
>       "Action": "ssm:GetParameter",
>       "Resource": "arn:<partition>:ssm:<region>::parameter/aws/service/ami-amazon-linux-latest/*"
>     },
>     {
>       "Effect": "Allow",
>       "Action": ["iam:GetRole", "iam:GetInstanceProfile"],
>       "Resource": [
>         "arn:<partition>:iam::<account>:role/kleya-node-<region>",
>         "arn:<partition>:iam::<account>:instance-profile/kleya-node-<region>"
>       ]
>     },
>     {
>       "Effect": "Allow",
>       "Action": "iam:PassRole",
>       "Resource": "arn:<partition>:iam::<account>:role/kleya-node-<region>",
>       "Condition": { "StringEquals": { "iam:PassedToService": "ec2.amazonaws.com" } }
>     },
>     {
>       "Effect": "Allow",
>       "Action": ["kms:DescribeKey", "kms:ListResourceTags", "kms:Encrypt"],
>       "Resource": "arn:<partition>:kms:<region>:<account>:key/*",
>       "Condition": { "StringEquals": { "aws:ResourceTag/kleya:managed": "true" } }
>     }
>   ]
> }
> ```
>
> It grants **no** `iam:CreateRole`, `iam:PutRolePolicy`, `iam:PassRole` on `kleya-controller-*`, or `kms:CreateKey` permissions, so a compromised controller cannot escalate IAM rights or launch another controller.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Removing (Modify)

Current text:

> - **Instances of others.** An instance without that tag that uses the instance profile `kleya-node-<region>` would lose its role, so it stops the plan and each step in the same way, in the same states.

Becomes:

> - **Instances of others.** An instance without that tag that uses the instance profile `kleya-node-<region>` or `kleya-controller-<region>` would lose its role, so it stops the plan and each step in the same way, in the same states.

Current text:

> - **Order.** The policies for the bucket of the setup, the other policies for Spaces, `kleya-enroll`, the instance profile after its role was taken out, the role, the security groups, the bucket, the keys. The policies that name the bucket go first, so that no Node keeps rights to a name that somebody else could take.

Becomes:

> - **Order.** The policies for the bucket of the setup, the other policies for Spaces (on both `kleya-node-<region>` and `kleya-controller-<region>` when present), `kleya-controller-launch`, `kleya-enroll`, the instance profiles after their roles were taken out, the roles, the security groups, the bucket, the keys. The policies that name the bucket go first, so that no Node or controller keeps rights to a name that somebody else could take.

Current text:

> - **The way back.** The last lines name the `setup` command with a `--space-access` for each access that goes, or a `--space` if the bucket goes or is gone.

Becomes:

> - **The way back.** The last lines name the `setup` command with `--controller` if the controller role or profile goes, and a `--space-access` for each access that goes, or a `--space` if the bucket goes or is gone.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Permissions of the operator (Modify)

Current text:

> **Setup is for administrators.** Whoever may create a role, write its policy and pass it to an instance can give an instance any right in the account. No limit on names changes that. The launch policy has none of these rights: it passes only `role/kleya-node-<region>`, only to EC2.

Becomes:

> **Setup is for administrators.** Whoever may create a role, write its policy and pass it to an instance can give an instance any right in the account. No limit on names changes that. The worker launch policy (and the controller's `kleya-controller-launch` policy) has none of these rights: it passes only `role/kleya-node-<region>`, only to EC2. An operator who launches a cloud controller with `--role controller` additionally needs `iam:GetRole`, `iam:GetInstanceProfile`, and `iam:PassRole` (to EC2) on `role/kleya-controller-<region>` — permissions never granted to `kleya-controller-<region>` itself.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> **On a Node** nothing creates a `config.toml`. `RemoteMachine` cannot write one, because it refuses files in `.config/kleya/`, and the setting of the controller is not sent, because it names a disk of another machine.

Becomes:

> **On a worker Node** nothing creates a `config.toml` (on a persistent cloud controller, bootstrap writes `~/.config/kleya/config.toml` with `host_role = "controller"` and provider settings, but no `[spaces]` table). `RemoteMachine` cannot write one, because it refuses files in `.config/kleya/`, and the setting of the controller is not sent, because it names a disk of another machine.

### `.specs/08-testing.md` → Regression coverage (Add)

Add to the bullet list in `## Regression coverage`:

> - Verify persistent cloud controllers: test `Config.host_role` validation across all four config formats and confirm `host_role = "controller"` selects the user runtime directory even when `/run/kleya/kleyad.sock` exists while permitting `kleya creds store` and `approve` (and keeping worker Nodes without `host_role = "controller"` refused); exercise `kleya node provider setup aws --controller` and `teardown` against the fake AWS account verifying `kleya-controller-<region>` tags, inline policy snapshots (confirming `iam:PassRole` targets only `kleya-node-<region>` and denies terminating `kleya:role=controller` instances), and teardown refusal while a controller instance or profile user exists; snapshot the `role = "controller"` AL2023 bootstrap script confirming `kleya-node-aws` installation, `host_role = "controller"` config generation, and zero embedded secrets; and verify `kleya list` role display and `kleya terminate` controller confirmation prompt.

---

## Type changes

```json
{
  "$comment": "Folds into .specs/canonical-types.schema.json on merge. New: HostRole. Changed: Config gains optional host_role (default workstation); all existing Config properties are kept.",
  "$defs": {
    "HostRole": {
      "type": "string",
      "enum": ["workstation", "controller"],
      "description": "Role of this host when running kleya CLI. controller separates user controller kleyad from /run/kleya/kleyad.sock and permits kleya creds store and approve."
    },
    "Config": {
      "type": "object",
      "description": "Top-level provider-neutral loaded configuration. Source format may be TOML, YAML, JSON, or JSONC.",
      "additionalProperties": false,
      "properties": {
        "host_role": {
          "$ref": "#/$defs/HostRole",
          "default": "workstation"
        },
        "default_provider": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "#/$defs/PluginName" }
          ],
          "default": null
        },
        "default_library": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "#/$defs/LibraryName" }
          ],
          "default": null
        },
        "capabilities": {
          "$ref": "#/$defs/CapabilitiesCfg"
        },
        "credentials": {
          "$ref": "#/$defs/SessionSources"
        },
        "spaces": { "$ref": "#/$defs/SpacesCfg", "default": {} },
        "providers": {
          "type": "object",
          "description": "Opaque per-plugin configuration tables validated strictly by each kleya-node-<name> plugin.",
          "propertyNames": { "$ref": "#/$defs/PluginName" },
          "additionalProperties": { "type": "object" },
          "default": {}
        }
      }
    }
  }
}
```

```json
{
  "$comment": "Folds into .specs/nodes/specs/canonical-types.schema.json on merge. New: NodeRole. Changed: NodeBackendInfo gains optional supports_controller; NodeLaunchSpec, ProviderNode, and NodeProviderRequest (enrollment-preflight) gain optional role; SetupSpec gains optional controller.",
  "$defs": {
    "NodeRole": {
      "type": "string",
      "enum": ["worker", "controller"],
      "description": "Operational role of a compute Node. worker is an ephemeral execution Node; controller is a persistent orchestrator host."
    },
    "NodeBackendInfo": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "node_kind", "enrollment_modes", "markets", "spaces"],
      "properties": {
        "name": { "$ref": "#/$defs/BackendName" },
        "node_kind": { "$ref": "https://kleya.dev/schemas/core-canonical-types.schema.json#/$defs/NodeKind" },
        "enrollment_modes": {
          "type": "array",
          "minItems": 1,
          "uniqueItems": true,
          "description": "The first is the default.",
          "items": { "$ref": "#/$defs/EnrollmentMode" }
        },
        "markets": {
          "type": "array",
          "uniqueItems": true,
          "description": "Empty for a backend without markets.",
          "items": { "enum": ["spot", "on-demand"] }
        },
        "supports_controller": {
          "type": "boolean",
          "default": false,
          "description": "Whether this backend supports launching Nodes with role = controller."
        },
        "spaces": {
          "enum": ["mount", "copy", "none"],
          "description": "How a Node of the backend holds a Space."
        }
      }
    },
    "NodeLaunchSpec": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "launch_nonce", "controller", "enrollment", "enabled_capabilities", "release_artifacts", "dry_run", "provider_config"],
      "properties": {
        "name": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" },
        "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "backend": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BackendName" }] },
        "role": { "$ref": "#/$defs/NodeRole", "default": "worker" },
        "enrollment": { "$ref": "#/$defs/EnrollmentMode" },
        "delivery_key": { "type": ["string", "null"], "minLength": 1 },
        "instance_type": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "market": { "enum": ["spot", "on-demand", null] },
        "disk_gib": { "type": ["integer", "null"], "minimum": 1, "maximum": 65536 },
        "enabled_capabilities": {
          "type": "array",
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" }
        },
        "release_artifacts": {
          "type": "array",
          "maxItems": 16,
          "description": "Each binary at most once for a target. Empty for a development build, which needs artifacts in provider_config, and if provider_config has artifacts for both architectures.",
          "items": { "$ref": "#/$defs/ReleaseArtifact" }
        },
        "dry_run": { "type": "boolean" },
        "provider_config": { "type": "object" }
      }
    },
    "ProviderNode": {
      "type": "object",
      "additionalProperties": false,
      "required": ["provider", "scope", "node_id", "backend", "node_kind", "state", "managed"],
      "properties": {
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "scope": { "type": "string", "minLength": 1 },
        "node_id": { "$ref": "#/$defs/ProviderNodeId" },
        "name": { "type": ["string", "null"], "minLength": 1, "maxLength": 63 },
        "backend": { "$ref": "#/$defs/BackendName" },
        "node_kind": { "$ref": "https://kleya.dev/schemas/core-canonical-types.schema.json#/$defs/NodeKind" },
        "role": { "$ref": "#/$defs/NodeRole", "default": "worker" },
        "state": { "$ref": "#/$defs/ProviderNodeState" },
        "managed": { "type": "boolean" },
        "instance_type": { "type": ["string", "null"], "minLength": 1, "maxLength": 64 },
        "market": { "enum": ["spot", "on-demand", null] },
        "started_at": { "type": ["string", "null"], "format": "date-time" },
        "expires_at": { "type": ["string", "null"], "format": "date-time" },
        "summary": { "type": ["string", "null"] }
      }
    },
    "SetupSpec": {
      "type": "object",
      "additionalProperties": false,
      "required": ["direction", "backends", "spaces", "space_access", "release_artifacts", "delete_enrollment_key"],
      "properties": {
        "direction": { "enum": ["setup", "teardown"] },
        "account": { "type": ["string", "null"], "minLength": 1, "description": "Pinned provider account." },
        "backends": {
          "type": "array",
          "maxItems": 8,
          "uniqueItems": true,
          "description": "Empty selects the default of the provider.",
          "items": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$" }
        },
        "controller": {
          "type": "boolean",
          "default": false,
          "description": "When direction is setup, also provision the least-privilege cloud controller role and instance profile."
        },
        "spaces": {
          "type": "array",
          "maxItems": 16,
          "uniqueItems": true,
          "items": { "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$" }
        },
        "space_region": { "type": ["string", "null"], "minLength": 1 },
        "space_access": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/SpaceAccess" } },
        "release_artifacts": { "type": "array", "maxItems": 16, "description": "Empty if no backend builds from the binaries.", "items": { "$ref": "#/$defs/ReleaseArtifact" } },
        "delete_space_bucket": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BucketName" }] },
        "delete_enrollment_key": { "type": "boolean" }
      },
      "if": { "properties": { "direction": { "const": "setup" } } },
      "then": {
        "properties": {
          "delete_space_bucket": { "type": "null" },
          "delete_enrollment_key": { "const": false }
        }
      },
      "else": {
        "properties": { "controller": { "const": false }, "spaces": { "maxItems": 0 }, "space_region": { "type": "null" } },
        "if": { "properties": { "space_access": { "minItems": 1 } } },
        "then": {
          "properties": {
            "delete_space_bucket": { "type": "null" },
            "delete_enrollment_key": { "const": false }
          }
        }
      }
    },
    "NodeProviderRequest": {
      "description": "Line-delimited UTF-8 JSON-RPC request from kleya CLI to kleya-node-<provider>.",
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "describe-provider" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "enrollment-preflight" }, "backend": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/BackendName" }] }, "enrollment": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/EnrollmentMode" }] }, "role": { "$ref": "#/$defs/NodeRole", "default": "worker" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "spec"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "launch" }, "spec": { "$ref": "#/$defs/NodeLaunchSpec" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "timeout_seconds", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "wait-running" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "list" }, "name": { "type": ["string", "null"] }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "describe" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "launch_nonce", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "find-by-nonce" }, "launch_nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }, "provider_config": { "type": "object" } } },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind", "node_id", "provider_config"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "terminate" }, "node_id": { "$ref": "#/$defs/ProviderNodeId" }, "provider_config": { "type": "object" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["id", "protocol", "kind", "delivery_key", "host_id", "nonce", "controller", "node_endpoint", "secret_b64", "provider_config"],
          "properties": {
            "id": { "type": "integer", "minimum": 1 },
            "protocol": { "const": "node-provider/v1" },
            "kind": { "const": "enrollment-seal" },
            "delivery_key": { "type": "string", "minLength": 1 },
            "host_id": { "$ref": "#/$defs/ProviderNodeId" },
            "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "node_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "secret_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
            "provider_config": { "type": "object" }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["id", "protocol", "kind"], "properties": { "id": { "type": "integer", "minimum": 1 }, "protocol": { "const": "node-provider/v1" }, "kind": { "const": "cancel" } } },
        { "$ref": "#/$defs/SetupPlanRequest" },
        { "$ref": "#/$defs/SetupStepRequest" }
      ]
    }
  }
}
```

---

## Implementation notes

1. **Shared types and config:** Add `KLEYA_TAG_ROLE = "kleya:role"` in `crates/kleya-core/src/model/tag.rs` and `HostRole` (`Workstation` | `Controller`) on `Config` in `crates/kleya-core/src/config.rs` with `#[serde(default)]`. Add `NodeRole` (`Worker` | `Controller`), `NodeBackendInfo.supports_controller`, `NodeLaunchSpec.role`, `ProviderNode.role`, `SetupSpec.controller`, and `NodeProviderRequest::EnrollmentPreflight.role` (`#[serde(default, skip_serializing_if = "is_worker")]`) in `crates/node-core/src/provider.rs`.
2. **Runtime directory and `kleya creds` separation:** Update `resolve_runtime_paths` in `crates/kleya-cli/src/bus.rs` so `Config.host_role == HostRole::Controller` resolves to the user runtime directory (`$XDG_RUNTIME_DIR/kleya/` or `~/.config/kleya/run/`) instead of `/run/kleya` when `KLEYA_RUNTIME_DIR` is unset. Update `is_node` / `refuse_on_node` in `crates/kleya-cli/src/creds.rs:124-144` to accept `cfg: &ParsedConfig` and allow `store` and `approve` when `cfg.config().host_role == HostRole::Controller` (printing the Linux `0600` unencrypted storage warning on stderr).
3. **AWS controller setup and teardown:** Extend `crates/kleya-node-aws/src/setup.rs` (and `setup/plan.rs`, `setup/iam.rs`, `setup/teardown.rs`) with `Place::controller_role` (`kleya-controller-<region>`), `Place::controller_profile_arn`, the `kleya-controller-launch` inline policy builder (explicitly scoping `iam:PassRole` to `role/kleya-node-<region>` and denying termination of `kleya:role=controller` instances), and teardown checks for instances using `kleya-controller-<region>`.
4. **AWS controller launch and bootstrap:** Update `crates/kleya-node-aws/src/config.rs`, `crates/kleya-node-aws/src/ec2.rs`, and `crates/kleya-node-aws/src/bootstrap.rs` to read `controller_instance_type` and `controller_profile_arn`, default controller launches to `on-demand` + `t4g.small`, tag with `kleya:role=controller` (including any spot request), include `kleya-node-aws` in `release_artifacts` downloaded during controller bootstrap, and emit the initial `0600` `~/.config/kleya/config.toml` with `host_role = "controller"`. Review updated `insta` snapshots in `crates/kleya-node-aws/`.
5. **CLI flags and prompts:** Wire `--role` into `kleya launch` (`crates/kleya-cli/src/clap_args.rs`, `crates/kleya-cli/src/node.rs`), `--controller` into `kleya node provider setup`, the `role` column into `kleya list`, and the controller warning into `kleya terminate` (`crates/kleya-cli/src/node.rs`).
6. **Composition with refreshing S3 credentials:** A cloud controller running `kleya-spaced` against S3 via its IMDSv2 `kleya-controller-<region>` role requires `aws-config`'s `default-https-client` feature enabled in `crates/space-s3/Cargo.toml` so IMDSv2 credential refresh succeeds over HTTP without static credentials (tracked separately from this spec).

---

## Merge plan

1. Apply each `Proposed changes` block to its canonical page (`00-overview.md`, `01-domain-model.md`, `02-cli-surface.md`, `03-configuration.md`, `05-bootstrap-rendering.md`, `06-launch-and-connect.md`, `11-credentials-and-sso.md`, `architecture-principles.md`, `core/specs/03-capability-bus-ipc.md`, `cli/specs/01-command-tree.md`, `cli/specs/02-capability-lifecycle.md`, `nodes/specs/05-compute-provider-plugins.md`, `spaces/specs/06-ipc-and-daemon.md`, and `08-testing.md`) and set each modified page's `**Date:**` to the merge date.
2. Fold the `Type changes` fragments into `.specs/canonical-types.schema.json` (`HostRole`, `Config`) and `.specs/nodes/specs/canonical-types.schema.json` (`NodeRole`, `NodeBackendInfo`, `NodeLaunchSpec`, `ProviderNode`, `SetupSpec`, `NodeProviderRequest`).
3. Update user documentation (`docs/nodes.md`, `docs/aws-setup.md`, `docs/cli-reference.md`, `docs/configuration.md`, and `skills/using-kleya/SKILL.md`).
4. In this file, set `**Status:**` to `Merged` and add `**Merged:** YYYY-MM-DD` to the header.
5. Move this file to `.specs/changes/merged/` and prepend one `../` to each of its relative links (`../nodes/…` becomes `../../nodes/…`, `../../docs/…` becomes `../../../docs/…`).
6. Remove this file from the `### Proposed` list in `.specs/README.md` and add it under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- Running two `kleyad` processes on one Linux controller host — the system `kleyad.service` (`/run/kleya/kleyad.sock`, `/var/lib/kleya`) paired to the operator's workstation, and a user-level `kleyad` (`$XDG_RUNTIME_DIR/kleya`, `~/.config/kleya/daemon`) paired to worker Nodes — uses disjoint state directories, sockets, and `iroh` identities without port conflicts.
- An operator who moves Space ownership to a cloud controller understands that `~/.config/kleya/spaces/<name>.key` and `~/.config/kleya/creds/secrets/` on Linux are `0600` host files readable by any process running as `ec2-user`; keeping Space root keys on the laptop instead remains supported via `--grant-ttl-hours` (or delegated grants when available).

**Decisions**

- *Separate IAM role `kleya-controller-<region>` from worker role `kleya-node-<region>`.* **Grant EC2 launch/list/terminate permissions only to `kleya-controller-<region>`, and allow `iam:PassRole` only for `kleya-node-<region>`.** Ensures ephemeral worker Nodes never gain compute-control permissions and a compromised controller cannot escalate IAM privileges or launch a second controller.
- *Explicit `host_role = "controller"` in `~/.config/kleya/config.toml` instead of environment heuristics.* **Use a config field outside `RemoteMachine`'s writable paths to distinguish a cloud controller from a worker Node.** `RemoteMachine` already refuses writes under `.config/kleya/`, so worker Nodes keep strict refusal on `kleya creds store` and `approve` while cloud controllers run user-level `kleya` without colliding with `/run/kleya/kleyad.sock`.
- *Default `--role controller` to `on-demand` and `t4g.small`.* **Avoid Spot reclamation on the orchestrator.** An interrupted Spot controller would orphan running worker Nodes and active jobs; operators can still override `--market` or `--instance-type` explicitly.
- *Never copy workstation Space root keys or stored secrets during controller launch.* **Keep bootstrap inputs strictly public.** Preserves `05-bootstrap-rendering.md`'s public-only user-data invariant and lets each operator choose between controller-owned Spaces and laptop-owned Spaces with bounded grants.

**Open questions**

- *Systemd user service for controller `kleyad`.* Should controller bootstrap also enable a lingering user systemd unit (`loginctl enable-linger ec2-user`) so user-level `kleyad` and background orchestration survive disconnects without `tmux` or `systemd-run`, or leave process supervision to the operator's orchestrator?
- *Longer Space grant TTLs for persistent cloud controllers.* Should `kleya space attach --grant-ttl-hours` stay capped at its current limit or add a higher bound (for example 168 hours) when attaching a laptop-owned Space to a `controller` host?
