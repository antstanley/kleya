# 06 — Launch and Connect

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** Repo-wide

This page describes the runtime orchestration that turns `kleya launch`, `kleya connect`, and `kleya terminate` into authenticated `kleya/core/1` + `kleya/node/1` sessions across pluggable compute providers. See [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md) and [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md) for full cross-capability and plugin RPC flows.

---

## Responsibilities

Legacy SSH launch, `KeyStore` reconciliation, TCP-22 probing, SSH cloud-init waiting, and `execvp ssh` are removed. `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`) to create a cloud Node, waits for `Running` within `LAUNCH_WAIT_SECONDS_MAX` against the shared `CancellationToken`, enrolls over `kleya/core/1` via local `kleyad`, attaches any requested Space, applies `RemoteMachine`, runs `RemoteJob`, and opens a `kleya/node/1` interactive shell when `--connect` is passed. `kleya connect` opens a `kleya/node/1` PTY login shell directly via `kleyad`.

---

## Zero-config defaults

Provider-specific compute defaults (`region`, `instance_type`, `market`, `ami_alias`) belong to each `kleya-node-<provider>` plugin (`[providers.<name>]`; for `kleya-node-aws`: `eu-west-1`, `m8g.xlarge`, `spot` / `one-time`, `amazon-linux-2023-arm64`, zero-ingress `kleya-service` SG, encrypted root EBS volume), while `kleya` enforces shared wait budgets:

| Constant | Value | Purpose |
|---|---|---|
| `LAUNCH_WAIT_SECONDS_MAX` | `600 s` | Maximum wait for `ProviderNodeState == "running"` |
| Readiness budget | `900 s` | Maximum wait after `Running` for `kleya/core/1` enrollment and `kleya-noded` `Ready(true)` |

---

## Launch ↔ connect chaining

`kleya launch` does **not** auto-attach by default.

Validate local inputs (`RemoteMachine`, `RemoteJob`, `SpaceConfig`, terminal requirement for `--connect`) before spawning provisioning. With `--dry-run`, `kleya-node-<provider>` returns `dry_run_summary` without mutating cloud state or creating bindings. On a real launch, `kleya` verifies enrollment preflight (for `--enrollment secret`), generates a 32-byte random `launch_nonce`, invokes `Launch` + `WaitRunning` on `kleya-node-<provider>`, persists the pending `HostBinding`, and prints the Node summary (plus an `enroll with:` hint on `--enrollment fingerprint` without readiness).

Machine settings, jobs, `--space`, `--wait-bootstrap`, and `--connect` on a Node launch require authenticated Core enrollment over `kleya/core/1` and positive readiness reported by `kleya-noded` over `kleya/node/1`. Reject `--no-wait-bootstrap` with these options. Wait up to 900 seconds after `Running` for Core enrollment and Node readiness, then attach any requested Space via `kleyad`, apply `RemoteMachine`, run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages. Stopping on failure or cancellation leaves the Node running and preserves confirmed settings.

---

## Handle resolution (`connect`, `node`, `terminate`)

- Paired local `HostBinding`s allow `kleya connect` and `kleya node ...` against bare-metal, macOS, and container Nodes with zero cloud provider plugin invocation.
- For cloud Nodes, `kleya` queries the active `kleya-node-<provider>` plugin (`list` / `describe`):
  - 0 matches → `Error::InstanceNotFound` (3)
  - 1 match → verify `managed == true` (else `Error::UnmanagedNode`, 9) and match its local `HostBinding`
  - >1 matches → `Error::AmbiguousNodeHandle` (4)
- A handle whose `HostBinding` is `revoked` is refused with `ConfigInvalid` (2), before `kleyad` or a plugin is contacted, by every command that needs a paired Node, including `kleya cap --node` and `kleya space --node`. `kleya node revoke` and `kleya terminate` still accept it.

---

## Cancellation timeline

```text
SIGINT → main cancels shared CancellationToken
       → active node-provider/v1 plugin receives `cancel` RPC (2s grace, then stdin EOF)
       → kleyad.sock bus wait / readiness poll aborts immediately
       → NodeWaitCancelled / Cancelled → exit 130
```

Cancellation does not roll back provisioning already accepted by the cloud provider. In raw PTY mode, Ctrl-C transmits to the remote child while external SIGINT cancels the invocation.

---

## Terminate

`kleya terminate <handle> [--provider NAME] [--yes]` confirms interactively on stderr unless `--yes` is passed (declining exits `UserAborted`, 10). Before invoking `Terminate` on the active `kleya-node-<provider>` plugin (`node-provider/v1`), `kleya` checks whether the target Node holds active local Space leases and, if reachable, requests graceful flush and `ws release` over `kleyad`. `kleya` removes the local `HostBinding` only after authoritative termination confirmation from the provider plugin.

---

## Assumptions and open questions

**Assumptions**

- Cloud Nodes do not require public DNS or inbound firewall ports; outbound UDP/HTTPS reachability to `iroh` relays and release endpoints suffices.

**Decisions**

- *Provider lookup authoritative for cloud Nodes, `HostBinding` authoritative for trust.* **Never adopt an unknown Node by name alone.**
- *15-minute readiness budget.* **Allow 900 seconds after `Running` for `cloud-init`, `kleya/core/1` enrollment, and `kleya-noded` readiness.**
- *Graceful Space lease release before termination.* **Attempt Space flush and release before provider `Terminate`.** Prevents unnecessary `--takeover` quarantines when tearing down a healthy Node.

**Open questions**

- (None at this stage.)
