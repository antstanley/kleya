# 06 — Launch and Connect

**Status:** Draft · **Date:** 2026-12-20 · **Owner:** Ant Stanley · **Scope:** Repo-wide

This page describes the runtime orchestration that turns `kleya launch` and `kleya connect` into a working remote shell. Launch and connect use `CloudCompute` in both modes; only SSH depends on `KeyStore`. Cross-cutting concerns (cancellation, idempotency, error mapping) are handled by the ports described in [04-provider-port.md](04-provider-port.md), and remote service sessions follow [12-remote-service.md](12-remote-service.md).

---

## Responsibilities

Both modes use the same Running deadline. Only SSH uses `LaunchPlan`, `ConnectPlan`, SSH probes, grants, forwarding and `exec`. Service mode uses `ServiceLaunch`, an independent identity and a supervised remote connection.

1. For SSH (`launch --ssh`), build a `LaunchPlan` from CLI / config / defaults, validate it, and either print it (`--dry-run`) or execute.
2. For SSH, reconcile keys on non-dry launches. A mismatch and an orphan have distinct errors.
3. For SSH, ensure default resources (security group, template) idempotently, then `RunInstances` with the four management tags.
4. Wait for `state == Running` against a cancellable `Deadline` (both modes).
5. On SSH `--connect` (and equivalent post-launch path), TCP-probe port 22, optionally wait for cloud-init, then `execvp` ssh.

---

## Zero-config defaults

After provider setup, service launches retain region, profile, AMI, naming and Running deadline defaults. Resolve type and market from flags then compute defaults. Apply `defaults.spot_type` to spot requests and omit spot options for on-demand. Send the selected default VPC subnet directly. Use `kleya-service` with no ingress, no keypair, no SSH probe and no public DNS requirement. Outbound access to release artifacts, iroh discovery and relays is required. The existing template, key, port 22 and tmux defaults below apply only to legacy SSH launches.

`kleya launch --ssh` uses the following defaults without further flags or a configuration file:

| Option | Default | Resolution path |
|---|---|---|
| `region` | `eu-west-1` | `--region` → `KLEYA_REGION` → `Config::default_region` |
| `profile` | SDK chain | AWS profile selection follows the configuration precedence rules for AMI lookup and EC2 operations alike. |
| `template` | `default` | `--template <name>` → built-in `"default"`; auto-created if missing |
| `instance_type` | `m8g.xlarge` | CLI override or provider template. Automatic creation uses defaults.instance_type. |
| `market` | `spot` | Template creation uses defaults.market. Explicit spot sets one-time request options even for a persistent template. On-demand omits the request override. |
| `ami_id` | resolved at launch | SSM for default alias `/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64` |
| `subnet_id` | resolved for template construction | Lowest zone, then lowest ID in the default VPC response. EC2 receives no subnet selection. |
| `security_group_ids` | `kleya-default` SG | `ensure_default_security_group("kleya-default")`; opens `22/tcp` from `0.0.0.0/0` |
| `key_name` | `kleya-default` | Key from the provider default version, otherwise keys.default_key_name |
| Instance `Name` tag | `kleya-<adj>-<animal>` | `AdjAnimalIdGen::name()`; matches `^[a-z0-9][a-z0-9-]{0,62}$` |
| `user_data` | embedded `setup_devbox.sh.j2` | with ghostty terminfo block enabled |
| `ssh.user` | `ec2-user` | AL2023 |
| `ssh.tmux` | `true`, session `"kleya"` | overridable on standalone connect via `--no-tmux` / `--tmux-session` |
| `wait_timeout` | 600 s | `LAUNCH_WAIT_SECONDS_MAX` |
| `poll_interval` | 5 s | `LAUNCH_POLL_INTERVAL_SECONDS` |

The default SSH security group permits SSH from all IPv4 addresses on legacy `--ssh` launches. See [open questions](00-overview.md#assumptions-and-open-questions).

---

## `LaunchService::run` orchestration

[crates/kleya-core/src/commands/launch.rs](../crates/kleya-core/src/commands/launch.rs). This template plan, SSH dry-run line and submission sequence apply only to `launch --ssh`. Provisioning has no automatic rollback in either mode.

```
1. build_plan(opts)
   ├── TemplateName  = opts.template_name OR "default"
   ├── InstanceName  = opts.instance_name OR id_gen.name()
   ├── existing      = template_get_by_name(template_name)
   ├── template_key  = template_default_key(id) when existing
   ├── KeyName       = template_key or config.default_key_name
   └── AmiId         = compute.resolve_ami_alias(config.defaults.ami_alias)
                                              ↑ deterministic SSM lookup

2. Dry-run emits the plan through dispatch and returns before ensure_template.

3. ensure_keypair(&plan.key_name), then ensure_template only if missing
   ├── resolve_default_subnet()                   ← lowest AZ and subnet ID
   ├── ensure_default_security_group("kleya-default")
   ├── render_user_data() → base64 (gzip+b64 or passthrough; see 05)
   ├── build TemplateSpec
   └── ensure_default_template(spec)

4. instance_launch(LaunchRequest {
       template, instance_name,
       instance_type_override, market_override, spot_type_override,
       extra_tags: [],
       key_name,
   })
   ↑ adapter adds Name + kleya:managed + kleya:template + kleya:key tags

5. instance_wait_running(inst.id, Deadline {
       timeout: 600s, poll_interval: 5s, cancel: opts.cancel,
   })
   ↑ wait_or_cancel observes the token without waiting a full interval
```

Provisioning has no general rollback. Key regeneration can remove an existing registration. List shows managed instances, but does not inventory keys, security groups or templates.

LaunchPlan carries template, instance_name, key_name, ami_id and regenerate_key. The AMI lookup also runs for an existing template, whose image the launch request does not override. The dry-run path resolves the plan once and returns before key reconciliation or provisioning. Dispatch prints `template=<name> instance=<name> key=<name> ami=<id>` in that order with a final newline. No attach or wait follows.

---

## Keypair lifecycle

Reconcile keys only for real SSH launches. Service planning and execution skip SSH key and template checks entirely.

`LaunchService::ensure_keypair` uses KeyState::observe to distinguish Synced, LocalOnly, CloudOnly and Absent on every non-dry SSH launch. The full lifecycle table is in [01-domain-model.md](01-domain-model.md#lifecycle-keypair). Summary:

```
match (local_exists, cloud_fingerprint) {
    (true,  Some(cloud_fp)) => compare local and remote, return KeyMismatch if different,
    (true,  None)           => ensure_default_keypair(local_pub),  // re-register
    (false, Some(_)) if regenerate_key => delete remote, generate and import,
    (false, Some(_))        => Error::KeyOrphaned,
    (false, None)           => generate Ed25519 → import,
}
```

A real launch reconciles the selected key before creating a template or running an instance. Both dry-run and launch read the provider template first. Only a real launch can generate or import a key. The request specifies the same name for the instance key and its `kleya:key` tag.

Rechecking an existing template catches local or remote key drift before launch.
`--regenerate-key` authorizes [deletion](04-provider-port.md#idempotency-contract)
only for a cloud-only key, including a key selected from an existing template. It
never bypasses a fingerprint mismatch. Deletion, generation and import are separate
steps. If generation fails after deletion, the old registration is gone. If import
fails after generation, the next launch observes the remaining local and cloud state.
Dry-run skips these checks and cannot establish whether regeneration is needed.

---

## `ConnectService::plan` orchestration

The `kleya:transport=iroh` tag selects service mode. Require management and reject any SSH key or template tag. After launch recovery, require a matching `RemoteBinding` for access. Missing trust on a valid service target is a trust failure. Reject malformed or duplicate transport, key or template tags and unknown transport values before filtering invalid tags. A binding with a missing transport tag fails closed. If binding lookup fails, never treat that error as evidence of absence. When the transport tag and binding are both absent, only a valid `kleya:key` or a managed instance with a valid `kleya:template` identifies legacy SSH. Preserve the explicit-ID key rule and apply default key fallback only to identified managed legacy instances without a key tag. Never use management alone as transport evidence.

For identified SSH targets, planning validates static choices without discovering accounts, invoking helpers, prompting for store access or acquiring session grants. On execution, confirm the managed destination and any persistent delivery, then check remote capability. Present each intended identity using public metadata only. When discovery would require secret access, require an explicit identity before proceeding. Obtain every confirmation before clearing prior grants and requesting replacements. Verify each issued identity and expiry before delivering any values. A mismatch, cancellation or partial failure discards the entire new set and prevents sync and attachment. Existing cleanup, post-sync checks and session lifetime rules apply to every provider.

ConnectPlan includes an SshCommand (program and ordered args), instance ID, endpoint, login target, key path, ordered sync paths, credential preset flags and delivery policy (`credentials`), and configured source bindings (`credential_sources`). For execution with a preset selected, resolve a managed target, confirm the destination and display the intended source identity without secrets. Reject an unverified identity, unsupported capability or ambiguous source before granting access. The print branch returns before execution.
After readiness, before any requested directory sync or attachment, reconcile the requested set with any prior Kleya-managed session state. Disablement, including an empty selection, removes stale grants on supported boxes. Abort on cleanup or preparation failure. Report incomplete cleanup without values. Existing shells can retain earlier values. Reattachment does not refresh those shells.

Append ad-hoc entries after configured entries in each list. A listener is a bare decimal port, host:port or absolute Unix socket path. A destination is host:port or an absolute Unix socket path. Use brackets for IPv6 and decimal ports 1 through 65535. CLI forwarding joins listener and destination with a colon outside brackets. Socket paths containing colons are unsupported. Reject empty hosts, malformed addresses and relative sockets. Non-loopback listeners require an explicit address.
Reject duplicate normalized listeners within a direction and duplicate sync destinations. Reject typed forwards combined with raw forwarding options in extra_args. Dispatch validates the merged forwarding options before provisioning. The sync step checks all local source directories after session preparation and before the first transfer. The preview returns before sync.

[crates/kleya-core/src/commands/connect.rs](../crates/kleya-core/src/commands/connect.rs).

```
1. resolve(opts) → Instance
   ├── opts.explicit_instance_id    → instance_describe
   ├── opts.handle starts with "i-" → instance_describe
   └── otherwise                    → instance_list(filter = name + managed_only)
                                          ├── 0 matches  → Error::InstanceNotFound
                                          ├── 1 match    → use it
                                          └── >1 matches → Error::AmbiguousHandle

2. select_transport(&raw_inst)
   ├── kleya:transport=iroh (managed, no key/template tag) → service shell over iroh PTY
   ├── valid kleya:key or (managed + valid kleya:template) → SSH ConnectPlan below
   └── otherwise / malformed / conflicting                 → fail closed

3. validate(opts.tmux_session) if present (regex ^[a-z0-9_-]{1,63}$, SSH only)

4. resolve_key(&inst) → KeyName (identified SSH target only)
   ├── tag kleya:key present                              → that value
   ├── tag kleya:managed=true + valid kleya:template      → config.keys.default_key_name (validated)
   └── neither                                            → Error::UnmanagedInstance

5. key_path = key_store.private_path(&key_name)     ← mode 0600 asserted

6. endpoint = inst.public_dns or Error::NoPublicDns

7. command = build_command(endpoint, key_path, opts)

8. return ConnectPlan { command, instance_id, endpoint, key_path, target, paths, credentials, credential_sources }
```

The CLI's `Cmd::Connect` arm then:

- If `--print`: shell-quote `plan.command` and emit on stdout, exit 0.
- Otherwise: `probe_ssh_ready(endpoint, instance_id, cancel)` then reconcile session grants and perform requested syncs before `Command::new(plan.command.program).args(&plan.command.args).exec()`. The `exec()` call replaces the kleya process with `ssh`; on failure (`NotFound`, EACCES, etc.) the syscall returns and we map to `Error::Io`.

### Argv assembly

The git preset permits agent access only for the selected SSH session and copies only explicitly selected public identity fields. It never copies a complete configuration file. The github preset governs GitHub CLI access separately. Any selected preset rejects all raw SSH arguments and enforces the [user and terminal checks](03-configuration.md#validation). With typed forwarding alone, the conflict check targets raw forwarding and connection-sharing options. Keep secret values out of argv, previews, tracing and errors.

Emit normalized forwards in order after configured extra arguments and before the TTY and destination arguments. Port forwarding sets `ExitOnForwardFailure=yes`, `ControlMaster=no` and `ControlPath=none`. Forwards last only for the SSH process. SSH reports bind failures after process replacement. Kleya can run cleanup on a failed sync, final check or exec, but cannot intercept failures once SSH takes over.
After readiness and any authorized session preparation, before process replacement, run requested rsync-push entries sequentially with the resolved identity, endpoint and host-key policy. Copy directory contents without deleting unrelated destination files. Expand a leading home shorthand on the corresponding host. Stop on first failure. Earlier copies can remain. If session credentials were prepared, invoke the same cleanup as for failed attachment. No supervisor or live mounts are involved.

Session setup, credential-bearing SSH and associated syncs ignore local SSH configuration and restrict authentication to the selected key. The interactive command uses SendEnv for KLEYA_SESSION and invokes the session helper instead of direct tmux. Git adds `-A` only during execution. The helper receives `open`, the delivery mode and, when tmux is enabled, the session name. After sync, Kleya rechecks grant expiry and the selected Git agent fingerprint before replacing the process.
An empty selection calls cleanup independently of SSH environment support. If the helper is absent but the session directory remains, cleanup fails. For replacements, Kleya clears prior grants after all confirmations and before requesting new values. See the [provider contract](11-credentials-and-sso.md#session-provider-contract). Without presets, ConnectService::build_command constructs the following SSH invocation.

```
ssh -i <key_path>
    -o StrictHostKeyChecking=accept-new
    -o ServerAliveInterval=30
    -o ConnectTimeout=10
    -o "SetEnv TERM=<config.ssh.term>"         # only if ssh.term is non-empty
    [config.ssh.extra_args…]
    [normalized forwarding options…]
    -t <config.ssh.user>@<endpoint>
    tmux new-session -A -s <session>           # only if ssh.tmux && !--no-tmux
```

`-A` attaches to or creates the named session; `-t` forces a TTY. `--no-tmux` drops the trailing `tmux …` argv. `--tmux-session <s>` substitutes the session name after passing the `^[a-z0-9_-]{1,63}$` regex.

`SetEnv TERM=<ssh.term>` (default `xterm-256color`) overrides the `TERM` that `-t` would otherwise forward from the operator's `$TERM`. Terminals whose terminfo is absent on the remote — e.g. `xterm-ghostty` — would otherwise break tmux/ncurses with `missing or unsuitable terminal`. Setting `ssh.term = ""` forwards the local `$TERM` unchanged (rely on `bootstrap.install_ghostty_terminfo` to provide the matching terminfo server-side).

### Key-name fallback semantics

Only an identified SSH target can reach key selection. A valid key tag selects its key. Without that tag, require both management and a valid template tag for default key fallback, including on explicit ID lookup. Other instances return `Error::UnmanagedInstance`.

---

## SSH readiness probe

[crates/kleya-cli/src/ssh_probe.rs](../crates/kleya-cli/src/ssh_probe.rs).

```rust
pub async fn probe_ssh_ready(
    endpoint: &str,
    instance: &InstanceId,
    cancel: &CancellationToken,
) -> Result<()>;
```

Named constants from `kleya_core::limits`:

| Constant | Value |
|---|---|
| `SSH_PROBE_PORT` | 22 |
| `SSH_PROBE_TIMEOUT_SECONDS` | 180 |
| `SSH_PROBE_INTERVAL_SECONDS` | 3 |
| `SSH_PROBE_TCP_TIMEOUT_MS` | 2 000 |

```
loop {
    if elapsed >= TIMEOUT → Error::SshNotReady { instance, elapsed_seconds }
    try TcpStream::connect("<endpoint>:22") with 2s timeout
        Ok(Ok(_)) → return Ok(())
        else      → wait_or_cancel(INTERVAL, cancel)
                       true  → Error::Cancelled { instance }
                       false → retry probe
}
```

The probe checks the interval at compile time, asserts a nonempty endpoint and checks elapsed time in the loop.

---

## Cloud-init wait

The SSH probe, command and wait expression below apply only to SSH. Service readiness uses authenticated cloud-init status.

`probe_ssh_ready` confirms only that port 22 is reachable — the instance may still be mid-bootstrap. When the operator wants to land on a fully bootstrapped SSH box, they ask for the cloud-init wait:

- `--wait-bootstrap` runs `cloud-init status --wait` over SSH explicitly.
- `--connect` implies the wait unless `--no-wait-bootstrap` is also passed.

```
ssh -o ForwardAgent=no -o ClearAllForwardings=yes -o ControlPath=none \
    -i <key_path> -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 \
    <ssh.user>@<endpoint> cloud-init status --wait
```

The bootstrap wait and interactive plan both use ConnectService::resolve_key. The SSH subprocess has a separate 900-second total budget (CLOUD_INIT_TIMEOUT_SECONDS) including connection setup. A timeout or nonzero status returns CloudInitFailed (8). Cancellation returns Cancelled (130). Dropping the wait kills the local SSH child without stopping remote initialization. Dispatch computes the wait decision as follows.

```rust
args.wait_bootstrap || (args.connect && !args.no_wait_bootstrap)
```

Four unit tests pin the truth table; see [02-cli-surface.md](02-cli-surface.md) for the user-facing flag semantics.

---

## Launch ↔ connect chaining

`kleya launch` does **not** auto-attach by default in either mode.

Validate and snapshot local inputs before provisioning. Service dry-run prints `transport=iroh instance=<name> ami=<id> type=<type>` and returns without creating identities, binding sockets or mutating cloud state. On a real service launch acquire the controller lock and resolve any interrupted submission first. Then validate delivery prerequisites for secret mode, prepare the identity and generate the launch nonce. Before submission privately journal the nonce, controller, enrollment parameters and verified provider context. Submit the request, persist the pending binding for the returned ID, then wait for Running and print the instance record.

After an interrupted submission check the journal under the controller lock on the next real service launch or service access in that context. Query `instances_by_launch_nonce` before new submission or enrollment. Recover only a single matching live managed service instance. Commit its pending binding only if absent. Preserve any matching binding already committed. Report the recovered ID and stop a new launch with Io (74) before creating a second box. For missing, ambiguous or conflicting evidence report the unresolved launch and refuse to retry automatically. A definitive provider refusal before creation clears the failed submission journal. Clear the journal after binding commit or confirmed termination of the uniquely matched instance. If the binding cannot be persisted, report the known instance ID for termination and deny enrollment. Never adopt an unbound instance by name.

After a successful service launch without requested readiness print the applicable hints and return. A later command completes pending enrollment. Never resume a machine change, job or attachment from the launch journal.

Machine settings, jobs, `--wait-bootstrap` and `--connect` on a service launch require authenticated readiness. Reject `--no-wait-bootstrap` with these options. Use one connection across the requested stages. Wait up to 900 seconds after Running for enrollment and a successful cloud-init status reported by the service. Apply machine settings, run the job and open the shell in that order, skipping omitted stages. Stop on failure. Cancellation leaves the instance running and preserves confirmed settings. Standalone work uses the same trust and readiness checks with a fresh 900-second deadline starting at invocation. Enrollment and revocation perform only their own trust exchange within that deadline. For a local terminal adapter the child owns readiness.

For `kleya launch --ssh`, the four meaningful invocations are:

| Flags (`launch --ssh`) | Behaviour |
|---|---|
| no flags | Wait for `Running`, print `id name dns` followed by a `connect with: kleya connect <name>` hint, exit 0. Operator runs that next. |
| `--wait-bootstrap` | Print the hint, probe TCP 22 and wait for cloud-init without attaching. |
| `--connect` | After Running, probe TCP 22, wait for cloud-init, plan by ID and exec SSH. |
| `--connect --no-wait-bootstrap` | After Running, probe TCP 22, plan by ID and attach without waiting for cloud-init. |

The `launch --ssh --connect` path reuses the same `ConnectService::plan` as `kleya connect`, with `explicit_instance_id` set to the newly launched id so the resolution skips the tag query.

---

## Cancellation timeline

```text
SIGINT → main cancels shared token
       → instance or TCP polling observes cancellation during interval wait
       → cloud-init wait races the token against the SSH child
       → Cancelled { instance } → 130
```

The three waits observe the same signal at different points. Cancellation does not roll back provisioning.
AWS calls already in progress can complete. After process replacement SSH handles terminal signals.

## Terminate

`TerminateService::terminate_by_handle(&str)` (in [commands/terminate.rs](../crates/kleya-core/src/commands/terminate.rs)) reuses the same handle-resolution outcomes as `connect`:

- Handle starting with `i-` → `InstanceId::new(handle)`.
- Otherwise → `instance_list(InstanceFilter { name, managed_only: true })` → exactly-one or `InstanceNotFound` / `AmbiguousHandle`.

The service calls `instance_terminate(id)` without a second lookup. Direct ID termination does not check management tags. Dispatch prompts before resolution unless `--yes` is present.

Submission alone does not prove termination. Invalidate attempts on observed shutdown, close active sessions and remove the matching binding only after authoritative termination confirmation. Recheck on later lookup. A failed lookup never authorizes reuse.

---

## Assumptions and open questions

**Assumptions**

- SSH attachment requires public DNS. When the launch result has no name the connect hint uses the instance ID. A missing endpoint during SSH attachment returns `Error::NoPublicDns`. Service launches and service connections do not require public DNS.
- `ssh-keyscan`-style hostkey-strict mode is not the desired UX on SSH boxes. `StrictHostKeyChecking=accept-new` accepts the first key seen and rejects on later mismatches — operators must clear `~/.ssh/known_hosts` to re-accept a recreated SSH instance with a reused name.
- `cloud-init status --wait` is available on the AL2023 image; the bootstrap script does not need to install it.

**Decisions**

- *Selection and trust.* **Kept provider lookup authoritative and stored service trust locally.** A binding cannot select an instance by itself.
- *Key reconciliation (SSH only).* **Used the existing default version as the source of key identity.** Explicit templates can use a different key from the local default. Dry-run remains read-only.
- *Wait budget.* **Allowed 15 minutes for bootstrap.** Installation can continue beyond the TCP readiness window or initial iroh dial. The timeout bounds the local wait independently of instance creation.
- *`--connect` implies cloud-init wait.* **Operators want to land on a finished box; the implicit wait avoids a confused "why is `claude` not on the path?" report.** On `launch --ssh`, `--no-wait-bootstrap` is the explicit opt-out; service work always requires authenticated readiness.
- *Process ownership.* **Used exec for SSH attachment and supervised iroh sessions in the CLI.** On SSH, `ssh` inherits the process ID and handles subsequent terminal signals.
- *Probe TCP-22 rather than full SSH handshake (SSH only).* **Faster, simpler, and good enough for legacy SSH readiness.** SSH key exchange adds a couple seconds without changing the answer for a freshly booted SSH instance.

**Open questions**

- Should on-demand explicitly override an existing spot template?
