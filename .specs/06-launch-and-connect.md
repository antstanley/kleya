# 06 — Launch and Connect

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** Repo-wide

This page describes the runtime orchestration that turns `kleya launch`, `kleya connect`, and `kleya terminate` into authenticated `kleya/core/1` + `kleya/node/1` sessions across pluggable compute providers. See [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md) and [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md) for full cross-capability and plugin RPC flows.

---

## Responsibilities

Legacy SSH launch, `KeyStore` reconciliation, TCP-22 probing, SSH cloud-init waiting, and `execvp ssh` are removed. `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`) to create a cloud Node, waits for `Running` within `LAUNCH_WAIT_SECONDS_MAX` against the shared `CancellationToken`, enrolls over `kleya/core/1` via local `kleyad`, attaches any requested Space, applies `RemoteMachine`, runs `RemoteJob`, and opens a `kleya/node/1` interactive shell when `--connect` is passed. `kleya connect` opens a `kleya/node/1` PTY login shell directly via `kleyad`.

---

## Zero-config defaults

Provider-specific compute defaults (`region`, `instance_type`, `disk_gib`, `market`, `ami_alias`) belong to each `kleya-node-<provider>` plugin (`[providers.<name>]`; for `kleya-node-aws`: `eu-west-1`, `m8g.xlarge`, `spot` / `one-time`, `amazon-linux-2023-arm64`, zero-ingress `kleya-service` SG, encrypted root EBS volume of 100 GiB), while `kleya` enforces shared wait budgets:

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
- A handle is the ID of a Node or its exact name, and never a pattern. A name or ID on this host comes first.
- For cloud Nodes, `kleya` queries the active `kleya-node-<provider>` plugin. It asks `describe` for the handle as an ID first. Only if the answer is `not-found`, `config-invalid` or another Node does it ask `list` for the handle as a name. Any other failure ends the command, because a Node whose name looks like that ID would be the wrong one. From the answer to `list` it takes only Nodes with exactly that name:
  - 0 matches → `Error::InstanceNotFound` (3)
  - 1 match → verify `managed == true` (else `Error::UnmanagedInstance` or `Error::UnmanagedNode`, 9), also for a Node found by its ID, and match the local `HostBinding` with that `host_id`. A binding whose name on this host is that ID, or one of another provider, is of another Node
  - >1 matches → `Error::AmbiguousHandle` or `Error::AmbiguousNodeHandle` (4). stderr names up to 8 of them by ID and state, because the provider can still list a terminated Node beside a new one of the same name
- A handle whose `HostBinding` is `revoked` is refused with `ConfigInvalid` (2), before `kleyad` or a plugin is contacted, by every command that needs a paired Node, including `kleya cap --node` and `kleya space --node`. `kleya node revoke`, `kleya terminate` and `kleya space revoke --node` still accept it. `kleya node revoke` also offers to end the Node's access to Spaces (see [Spaces of the Node](cli/specs/01-command-tree.md#spaces-of-the-node)).

---

## Cancellation timeline

```text
SIGINT → main cancels shared CancellationToken
       → active node-provider/v1 plugin receives `cancel` RPC (2s grace, then stdin EOF)
       → kleyad.sock bus wait / readiness poll aborts immediately
       → NodeWaitCancelled / Cancelled → exit 130
```

Cancellation does not roll back provisioning already accepted by the cloud provider. This holds for every step after the Node was started, including the machine settings, the job and the shell of `--connect`. The terminal becomes raw only once the shell runs. In raw PTY mode, Ctrl-C transmits to the remote child while external SIGINT cancels the invocation.

---

## Terminate

`kleya terminate <handle> [--provider NAME] [--yes] [--discard-unflushed]` ends a cloud Node in four steps:

1. **Confirm the Node.** A handle without a local `HostBinding` is resolved by the provider, and the binding of the Node that it names is then used. A binding of another provider than the active one is refused with `ConfigInvalid` (2), because an ID is unique only at its own provider. A Node that was enrolled by hand belongs to none. Unless `--yes` is given, `kleya` then asks `describe` for the Node and shows its ID and its name at the provider on stderr:

   ```text
   terminate 'dev' (i-0123456789abcdef0)? [y/N]
   terminate 'dev' (i-0123456789abcdef0), given as 'box'? [y/N]
   terminate i-0123456789abcdef0, which has no name? [y/N]
   ```

   What was typed at the terminal before the question does not answer it. If the Node cannot be described, for example because it is gone, or is not managed by Kleya, nothing is asked and the command fails with that error. The binding stays. With `--yes` the provider is told to end the Node of the binding all the same, and if it confirms that, the binding goes. After the answer the binding is read again, because the Node can have been paired in the meantime. SIGINT at this question declines it (`10`).
2. **Unmount its Spaces.** If the `HostBinding` is `paired`, `kleya` asks each Space configured on this host to unmount on the Node, through `kleyad` and without `--force`, and waits up to `TERMINATE_UNMOUNT_TIMEOUT_SECONDS` (35) for each. A Space that is not attached there, which the `kleyad` of the Node says with `not-found`, has nothing to confirm. That is asked twice, `TERMINATE_RECHECK_SECONDS` (3) apart, because a Space is unknown there while its daemon registers again, for example after a restart of `kleyad`. A completed unmount confirms that the Space's edits are stored and, if its grant was live, its leases released. A Space without a live grant that may hold unflushed edits, for example after a crash or a restart of the Node, refuses this unmount and is unconfirmed until it is attached again and flushed. If its daemon does not run although it has left a local store, `kleyad` answers `io` and not `not-found`, and the Space is unconfirmed too. The same holds for a contribution that a held workspace could not store, and for a pending shared change. What the Node cannot publish, such as a stash or a tag of a host with a limited grant, does not keep the Space from being confirmed. `kleya` names that data on stderr before it goes on, since it is lost with the Node. A store with edits in quarantine leaves the Space unconfirmed, because only that store can show them. If the daemon has no key and cannot list it, `kleya` says that there may be some. Any other answer, or none, leaves the Space **unconfirmed**. Once the Node cannot be reached, the Spaces not yet asked are unconfirmed as well. A `revoked` Node is not contacted, so every Space configured on this host is unconfirmed. A Node that was never paired holds no Space from this host. If the configured Spaces cannot be listed, the command fails, unless `--discard-unflushed` is given.
3. **Ask about unconfirmed Spaces.** `kleya` prints each one with the reason and asks on stderr:

   ```text
   space 'docs': no answer within 35 s
   space 'work': io error: the mountpoint is busy
   terminate 'dev' (i-0123456789abcdef0) although edits in Spaces 'docs', 'work' may not be stored and would be lost? [y/N] (60 s, then no)
   ```

   The question waits `TERMINATE_PROMPT_TIMEOUT_SECONDS` (60) for an answer. With `--discard-unflushed` it is not asked. `--yes` does not answer it.
4. **Terminate.** Each unconfirmed Space that can still be reached first gets an unmount with `--force`, which stores what it can within the same limit. Failures, and edits that could not be stored, are printed and do not stop the command. `kleya` then invokes `Terminate` on the active `kleya-node-<provider>` plugin (`node-provider/v1`) and removes the local `HostBinding` only after the plugin confirms the termination.

| Answer in step 3 | Node | Exit |
|---|---|---|
| `y` or `yes`, or `--discard-unflushed` | Terminated | `0` |
| Anything else, an empty line or end of input | Not terminated | `10` (`UserAborted`) |
| None within the limit | Not terminated | `10` |
| stdin or stderr is not a terminal | Not terminated; the question is not asked and the command ends at once | `10` |
| SIGINT | Not terminated | `130` (`NodeWaitCancelled`) |

The command has no `--json` output; stdout carries only `terminated <id>`. When the Node is not terminated, stderr says `node 'dev' was not terminated`, gives the reason, and names both ways on: repeat the command once the Spaces can unmount, or add `--discard-unflushed`. A Space that confirmed stays unmounted with its leases released, and `kleya space attach` attaches it again. An unconfirmed Space is as its failed unmount left it (see [Teardown and grant expiry](spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry)): still mounted and writable if the mountpoint was busy, or attached but not mounted, with its edits, if the flush failed. A flush that takes longer than the limit goes on after a no, and repeating the command once it has finished finds nothing left to confirm.

---

## Assumptions and open questions

**Assumptions**

- Cloud Nodes do not require public DNS or inbound firewall ports; outbound UDP/HTTPS reachability to `iroh` relays and release endpoints suffices.

**Decisions**

- *Provider lookup authoritative for cloud Nodes, `HostBinding` authoritative for trust.* **Never adopt an unknown Node by name alone.**
- *Exact handles.* **`kleya` and the plugin each compare the whole name.** Termination cannot be undone, and either of the two can be of an older version. `kleya` does not trust a plugin to compare names.
- *A failed lookup is no answer.* **Only an answer that the handle is no ID leads to a search by name.** Throttling or a lost connection says nothing about the ID.
- *15-minute readiness budget.* **Allow 900 seconds after `Running` for `cloud-init`, `kleya/core/1` enrollment, and `kleya-noded` readiness.**
- *Unmount Spaces before termination.* **Unmount each Space without force first, and ask if one does not confirm.** A forced unmount would cut off programs that use the mount before the operator has decided. The first attempt also avoids `--takeover` quarantines for a healthy Node.
- *A separate flag for losing edits.* **`--discard-unflushed`, not `--yes`.** `--yes` says that the right Node was named, and scripts pass it by habit. That edits would be lost is known only after the Spaces have answered.
- *Silence means no.* **After 60 seconds the Node is kept.** An unattended terminal must not hold the command for ever, and a Node that runs a little longer can still be terminated, while lost edits cannot be recovered.

**Open questions**

- (None at this stage.)
