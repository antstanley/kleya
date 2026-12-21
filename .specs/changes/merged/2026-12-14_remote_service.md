# Change: Run bootstrap jobs and coding harnesses through a remote Kleya service

**Status:** Merged · **Merged:** 2026-12-20 · **Date:** 2026-12-14 · **Owner:** Ant Stanley · **Target:** Repo-wide

Install a persistent Kleya systemd service during bootstrap. It connects back to the local CLI over [iroh](https://github.com/n0-computer/iroh), without SSH, a public hostname or inbound ports. Apply persistent machine settings and run individual jobs. Supervise coding harnesses directly with pipes or a PTY. Optionally delegate terminal sessions to a configured adapter such as Rex.

## Motivation

Kleya renders user data when it creates a template. Reusing that template also reuses its bootstrap. Changing a local script between launches does not change the existing template. A per-instance job lets operators keep a stable machine setup and vary the work performed on each box.

A developer can close the laptop, return later and send another job without re-enrolling the box. Service availability, harness lifetime and terminal persistence are separate concerns. A program consuming structured output needs separate stdout and stderr. An interactive user may want a PTY or a session managed by an external terminal.

**Default behavior.** Service mode is the default. Only explicit `--ssh` selects the legacy launch path. Existing boxes and templates are unchanged. Terminal adapters can run locally or remotely. First contact uses a single-use secret by default. Operators can explicitly verify a fingerprint instead. Reconnects use pinned iroh identities.

## Affected spec pages

| Page | Change |
|---|---|
| [Overview](../../00-overview.md) | kleya — Design Overview, Goals, Non-goals, Detail pages |
| [Architecture](../../architecture-principles.md) | Runtime model, Assumptions and open questions |
| [Domain](../../01-domain-model.md) | Entities, Relationships, Lifecycle: keypair, Required query patterns |
| [CLI](../../02-cli-surface.md) | Responsibilities, Subcommands, Output conventions, SIGINT handling, Assumptions and open questions |
| [Configuration](../../03-configuration.md) | Precedence, Canonical schema, Built-in defaults |
| [Provider](../../04-provider-port.md) | `CloudCompute` trait, Idempotency contract, AWS adapter — `AwsEc2`, Template versions, `RunInstances` tagging |
| [Bootstrap](../../05-bootstrap-rendering.md) | Template variables, Template body, Override semantics, End-to-end flow |
| [Launch and connect](../../06-launch-and-connect.md) | 06 — Launch and Connect, Responsibilities, Zero-config defaults, `LaunchService::run` orchestration, Keypair lifecycle, `ConnectService::plan` orchestration, Key-name fallback semantics, Cloud-init wait, Launch ↔ connect chaining, Terminate, Assumptions and open questions |
| New [12-remote-service.md](../../12-remote-service.md) | Enrollment, Machine settings, Job execution, Process I/O and terminals, File copy, Assumptions and open questions |
| [Errors](../../07-error-model.md) | Exit-code mapping |
| [Testing](../../08-testing.md) | Regression coverage, Acceptance checks beyond the current fixtures, Snapshot tests (`insta`) |
| [Credentials](../../11-credentials-and-sso.md) | Profile and region resolution |
| [Canonical types](../../canonical-types.schema.json) | Add service definitions and modify ManagementTagKey and ExitCode under `$defs` |

## Proposed changes

### `.specs/00-overview.md` → kleya — Design Overview (Modify)

Replace the opening zero-config sentence.

> After one-time provider setup, `kleya launch` requires no flags or operator config file. It provisions an Amazon Linux 2023 ARM box with a persistent Kleya service, installs the agent toolchain (zsh, tmux, git, rust, node, jj, python, uv, Claude Code) and prints a connect hint.

### `.specs/00-overview.md` → Goals (Modify)

Replace goals 1 and 3.

> 1. Launch with built-in compute defaults. Automatic enrollment requires provider delivery setup. Explicit fingerprint enrollment skips that requirement.
> 3. Create and reuse an egress-only service security group. Only SSH launches reconcile keys and templates and use the SSH group.

### `.specs/00-overview.md` → Non-goals (Modify)

> WireGuard and general mesh routing remain outside scope. SSH reachability is required only for the legacy route.

### `.specs/00-overview.md` → Detail pages (Add)

> | `12-remote-service.md` | Enrollment, machine settings, job execution and terminal sessions |

### `.specs/architecture-principles.md` → Runtime model (Modify)

Qualify the process replacement bullet and append the service lifecycle.

> Only SSH attachment replaces Kleya with ssh. For service attachment Kleya owns the transport and terminal until exit. During service operation, blocking process and filesystem work stays off the current-thread I/O loop.

> The Linux executable enters `kleya service` without loading operator configuration or provisioning clients. Only the selected enrollment adapter may initialize a workload client for protected delivery. A systemd unit starts it after cloud-final and network readiness, enables it across boots and restarts it on failure. Core owns validation and operation ordering. The CLI owns iroh, process supervision and terminal handling. Run as the development user with no added privileges. Jobs share that user's files, permissions, network access and trust boundary, including any existing sudo or instance-role access. There is no OCI runtime or sandbox.
>
> The CLI starts a per-user daemon on demand to own the durable iroh endpoint. Only one invocation may use the controller at a time. A second invocation reports busy. With `KLEYA_NO_DAEMON=1`, a single invocation can own the endpoint when the daemon is stopped. When the state directory is too long for the platform's Unix socket address, warn once on stderr and use that same direct mode. The remote service waits and retries while the controller is offline.
>
> The daemon accepts same-user clients over private Unix sockets, without inheriting operator credentials. At startup it closes every inherited descriptor above standard error before opening its own. The CLI verifies provider context and retains responsibility for enrollment and foreground I/O. Reuse requires the current paired record and matching endpoint IDs, scope, instance and launch nonce. Before reuse the daemon repeats `Park` and requires `Parked` within three seconds. It closes a silent session and waits for a new dial. For an invocation that has work, it does not hold the invocation back for that answer: the invocation's readiness check and first start follow the probe at once, and a session that stays silent answers them with a local `Stale` frame. The invocation then offers the same operation ID once more on the session the service dials next, and only if that session names the same service run. Otherwise it reports the outcome as unknown, unless it had no operation to start or the operation is a file fetch, which changes nothing on the box (see File copy). A session that is alive but answers later than three seconds is closed in the same way. Its service may already hold the start, so a service begins an operation, and from then on refuses its ID, only when the first stream that the controller sends for it arrives: the machine document, the job document, or a program's input stream. The controller sends that stream only after it has read the readiness reply on the same session. A service therefore opens a program's output streams, waits for its input stream and only then starts the program, under a PTY as well. A start left on a session the daemon gave up has begun nothing and is accepted on the next session. A terminal adapter request carries no stream and begins when it is read, so after a silent session the service refuses its repeat and the invocation reports the outcome as unknown. For an invocation without work, the daemon waits for `Parked` before it hands the session over. While no invocation wants them, the daemon holds incoming dials unanswered, at most 256 and none past the service's six-second dial bound, and drops the rest without a reply. Nothing about a held dial is authenticated, so the daemon knows each only by its source: the endpoint ID a relay vouches for, a directly connected IPv4 address, or a directly connected IPv6 /48. A direct dial counts only once its sender has returned a QUIC Retry token, which shows that it receives at that address. When more than 256 dials are held, the source holding the most loses its oldest, so services that share one address keep 256 held dials between them divided by the number of sources dialing. An invocation without a reusable session greets up to 64 held dials at once, each bounded by the ten-second hello timeout, and takes the first that matches its record. For a paired record, greet a relayed dial from the recorded service before any other, in place of another greeting if all are busy, and never greet a relayed dial from another endpoint ID. Otherwise greet a source with fewer than 16 greetings before one with more, then a source none of whose greetings in this invocation has run two seconds before one that has stalled so, then the source whose greetings have held places for the least time. Within one source greet the oldest dial that has not yet seen 64 newer ones arrive from it, then the newest of the rest. When every greeting is busy and a dial waits whose source has fewer than 16 greetings, cancel a greeting of a source that has more than 16, or of a source that has stalled if the waiting dial's source has not. Failing that, cancel a greeting that has had two seconds if it is from the waiting dial's own source, or from a source with more greetings that has held places for at least as long. A source that stalls thus cannot end the slow greeting of one that does not. Of the greetings that may be cancelled, take the one whose source has held places longest, then the oldest. Begin at most 256 greetings at once in one invocation and one every 16 ms after that. When that pace allows only one more greeting to begin, take the sources in that order for as long as each has a place for its dial, and give the greeting to the one among them that began a greeting longest ago. Sources whose greetings end at once thus delay a dial that has a place by 16 ms each and cannot take every turn. While the first source in that order waits for a place, greet no other dial and end no greeting, so that the greeting it waits for is still there when it may be cancelled. However fast other sources dial, they delay a dial's greeting by at most two seconds, and not at all once each has stalled or while three or fewer of them hold the greetings, unless about 32 or more sources a second that have not yet stalled each send a dial that does. Within its own source a dial waits at most two seconds unless 64 newer dials arrive from that source first. Not defended: a peer that shares the service's address or relay identity, one on the network path, a relay that misreports identities, and, for an unpaired record or a direct dial, a peer with enough distinct addresses or relay identities to supply those sources. After completed work the daemon requests `Park` and caches only sessions acknowledging `Parked`. Reset readiness and the per-invocation operation limit while retaining replay protection. Drop interrupted sessions without retrying work.
>
> Keep at most 16 idle sessions and exit after 15 minutes of inactivity. `kleya daemon status` reports stopped, running with a connection count, busy, or disabled by an overlong socket path. `kleya daemon stop` closes idle sessions and refuses during an active invocation. A process that closes its endpoint waits at most three seconds for the transport to drain closed connections.

### `.specs/architecture-principles.md` → Assumptions and open questions (Modify)

Scope the process replacement decision to SSH.

> *Process ownership.* **Kept exec for SSH and supervised service attachment in the CLI.** The controller must remain available while streaming.

### `.specs/01-domain-model.md` → Entities (Modify)

Qualify the four-key introduction in Tag and add the service entities. In Instance, distinguish listing from attachment validation.

> Listing retains its existing tag filtering. Attachment and service operations validate transport evidence on the selected raw provider record before discarding invalid tags.

> Service launches use Name and kleya:managed=true plus `KLEYA_TAG_TRANSPORT = "kleya:transport"` with value `iroh`. The four existing keys describe SSH launches. ManagementTagKey covers both sets.
>
> ServiceLaunch is the resolved input for a direct, keyless launch. RemoteMachine holds persistent settings, RemoteJob holds one execution request and RemoteArgv carries a literal program and arguments. TerminalAdapter describes how to create an optional external session. RemoteBinding records the authenticated relationship between one controller and one box.

### `.specs/01-domain-model.md` → Relationships (Modify)

Label the diagram and key fallback paragraph SSH only.

> The existing keypair relationships and key queries apply to SSH launches only. Service boxes have no `kleya:key`. Provider lookup remains authoritative for instance selection. A private local RemoteBinding indexed by provider, account, region and immutable instance ID supplies trust state only. Never reuse it by name or fall back to an SSH key for service boxes.

### `.specs/01-domain-model.md` → Lifecycle: keypair (Modify)

> Only non-dry SSH launches observe local and provider SSH keys. Service identity files have an independent lifecycle.

### `.specs/01-domain-model.md` → Required query patterns (Modify)

Update the query table’s launch and handle consumers.

> Only SSH launches require keypair and template lookups. Both modes resolve the image alias. Service launches also select a subnet directly. Remote commands use the managed name or ID lookup and require management even for explicit IDs.

### `.specs/02-cli-surface.md` → Responsibilities (Modify)

> Operator commands load and validate local configuration. Construct SSH dependencies only for operations that use them. Linux service commands bypass operator configuration and provisioning setup. Foreground service commands return child status separately from core errors.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Scope SSH help, wait precedence, attachment options, print and key resolution to legacy mode. Prefix legacy launch examples with `kleya launch --ssh`. Add this service synopsis alongside the legacy flags.

```text
kleya service [fingerprint]
kleya daemon status
kleya daemon stop
kleya launch [--service | --ssh] [--name NAME] [--instance-type TYPE] [--market spot|on-demand]
             [--dry-run] [--wait-bootstrap] [--no-wait-bootstrap] [--enrollment secret|fingerprint] [--machine FILE] [--remote-job FILE] [--connect]
kleya connect HANDLE [--instance-id ID]
kleya remote configure HANDLE FILE
kleya remote apply HANDLE FILE
kleya remote exec HANDLE -- PROGRAM [ARG...]
kleya remote harness HANDLE [--pty] -- PROGRAM [ARG...]
kleya remote terminal HANDLE [--local-adapter FILE] -- PROGRAM [ARG...]
kleya remote copy HANDLE SOURCE DEST [--force] [--resume]
kleya remote enroll HANDLE --fingerprint SHA256_HEX
kleya remote revoke HANDLE
```

> On Linux `kleya service` runs the installed unit's service. `kleya service fingerprint` prints the existing service key fingerprint without starting another endpoint or generating keys.
>
> `kleya daemon status` and `kleya daemon stop` inspect and stop the local connection daemon. They load no operator configuration and need no provider credentials. Status prints `stopped`, `running connections=N` or `running busy`. Stop prints `stopped` or fails while an invocation is active. Both print `disabled` with the reason when the socket path exceeds the platform limit.
>
> Service mode is the default. Only `launch --ssh` opts into SSH. Explicit `--template`, configured `bootstrap.user_data_path`, `--regenerate-key` and explicit SSH-only flags conflict with service mode. Reject them before provisioning and explain how to explicitly select legacy mode. Ignore configured template entries, SSH attachment preferences and `bootstrap.enable_credential_forwarding` in service mode after normal config validation. Reject explicit credential, forwarding, tmux and `--print` options for service targets before invoking any SSH helper. Never infer SSH launch mode from a template, config file or environment variable. Never switch transports on connection failure. Machine and job options conflict with `--ssh`.

> Resolve service handles to managed instances with the existing ambiguity and explicit ID rules. Launch uses the returned ID. Connect routes service boxes to a login shell over an iroh PTY. Service connect and PTY harness require a local terminal. Reject service launch with `--connect` and no terminal before real provisioning. Dry-run skips terminal checks. Positively identified SSH boxes retain their connect behavior. Require positive legacy identification before SSH attachment. An unknown transport fails closed. A missing binding, unreachable service or failed authentication never triggers SSH fallback. An explicit `remote` command requires a service box.
>
> Service launches default to `--enrollment secret`. Select `--enrollment fingerprint` before launch to avoid a secret delivery dependency. Explicit enrollment options conflict with `--ssh`. After a real fingerprint launch print the controller ID, target and verification instructions on stderr. Dry-run skips prompting and readiness. When a real fingerprint launch requests readiness, read the independently obtained full fingerprint from the controlling terminal before work. Without a terminal, reject that combination before launch. For a pending fingerprint launch without requested readiness, print a `remote enroll` hint before the connect hint. Until explicit verification succeeds, other operations on that pending fingerprint binding stop with enrollment instructions. For a pending instance, `remote enroll` accepts an independently obtained fingerprint explicitly, including recovery from an unavailable delivery adapter. Never replace a paired or revoked binding this way.
>
> Configure replaces persistent settings. Apply explicitly runs a job. Exec and harness start one foreground program with pipes. Harness also supports PTY mode. Terminal asks the selected adapter to create a session. Everything following `--` is literal argv. Revoke disables the controller on the box. Copy moves one regular file from or to the box. Exactly one of SOURCE and DEST begins with a colon and names the path on the box. Reject both or neither, and `--resume` on a copy to the box, before connecting. `--force` permits replacing an existing destination file.

```sh
kleya launch --name dev-box --machine machine.json --remote-job dev.json --connect
kleya remote configure dev-box machine.json
kleya remote apply dev-box dev.json
kleya remote exec dev-box -- git --version
kleya remote harness dev-box --pty -- claude
kleya remote harness dev-box -- codex exec -
kleya remote terminal dev-box -- agy
kleya remote terminal dev-box --local-adapter desktop.json -- claude
kleya remote copy dev-box :build/out.tar.zst ./out.tar.zst
kleya remote copy dev-box ./patch.diff :
```

### `.specs/02-cli-surface.md` → Output conventions (Add)

> Dry-run prints only its plan line on stdout. Real launch prints the existing instance record with a dash for absent DNS. Print the connect hint when no attachment follows. Launch and apply report job progress on stderr, labelled by step and channel. Standalone apply returns status only. Configure, enroll and revoke have no success payload. Prompts go to stderr and never consume piped program input. Foreground exec and harness reserve stdout for child stdout or PTY bytes. Pipe mode forwards child stderr to stderr. Kleya diagnostics also use stderr and never enter the child's input. Terminal prints the adapter's session reference and a newline on success. Copy prints `copied N bytes blake3=HEX` once the destination has its final name and nothing before. No payloads enter tracing.

### `.specs/02-cli-surface.md` → SIGINT handling (Add)

> Cancellation covers service enrollment, readiness, transfer and attached processes. In raw PTY mode Ctrl-C is a keystroke sent to the child. External SIGINT still cancels the invocation.

### `.specs/02-cli-surface.md` → Assumptions and open questions (Modify)

Qualify the SSH executable assumption and wait decision.

> Only SSH operations need a local ssh executable.
>
> *Bootstrap wait.* **Kept explicit wait precedence for SSH only.** Service work requires authenticated readiness.

### `.specs/03-configuration.md` → Precedence (Modify)

Restrict the opening preset paragraph to SSH attachments.

> Operator config remains local. Machine and job files are separate, versioned UTF-8 JSON documents supplied explicitly. Resolve cwd and environment from service defaults, then the active machine revision, then job overrides. Merge environment by key. Job overrides affect only that execution. They never update the machine record, controller identity or adapter selection. The program itself runs with the development user’s permissions.

### `.specs/03-configuration.md` → Canonical schema (Modify)

Replace the two comment lines above `[[templates]]`.

```toml
# SSH launches select templates with `kleya launch --ssh --template <name>`.
# A missing provider template is created only during a real SSH launch.
```

### `.specs/03-configuration.md` → Built-in defaults (Modify)

> Automatic template creation, default key fallback, SSH environment support and session provider defaults apply to SSH only. Service launch uses the global compute defaults and Ghostty switch.

### `.specs/04-provider-port.md` → `CloudCompute` trait (Add)

> `ensure_service_security_group(name, subnet_id)` returns a SecurityGroupId for an egress-only policy. `instance_launch_service(request: &ServiceLaunch)` returns one Instance. `instances_by_launch_nonce(nonce)` returns every matching Instance in the verified provider context. AWS queries by client token across all result pages. Validate the selected raw record before mapping for attachment, recovery and service operations. The provider adapter translates that policy to its native resources. The `EnrollmentProvider` port is separate from compute. Its controller side seals a secret for a resolved target. Its service side opens the opaque envelope for that workload. Only the adapter knows the provider identity mechanism. The pairing protocol requires no console reader, central Kleya broker or provider-specific resource IDs. Verify adapter prerequisites before automatic launch. If unavailable, explain how to select fingerprint enrollment and stop before provisioning. Existing SSH LaunchRequest and TemplateSpec stay unchanged. Fakes exercise launch without any console or SSH capability.

### `.specs/04-provider-port.md` → Idempotency contract (Add)

> Ensure the service group in the selected subnet’s VPC. On duplicate creation re-read the group. Check egress and absence of ingress on creation and reuse. Reject incompatible groups without altering them. Never call the SSH group helper.

### `.specs/04-provider-port.md` → AWS adapter — `AwsEc2` (Modify)

Scope subnet omission to template launches.

> Submit RunInstances with the resolved image, type, subnet, group, market and per-instance user data. Omit KeyName and launch template. Use `ServiceLaunch.nonce` as the idempotency token for identical request retries. Require IMDSv2. The service group is the only group attached.

> The AWS delivery adapter uses a dedicated symmetric KMS key and a restricted EC2 instance profile provisioned by the operator. For secret mode only, preflight the regional key and profile, then attach the profile at launch. The launcher needs permission to pass that role and encrypt with that key. The service uses only the instance role for decryption. Fingerprint mode requires neither resource.
>
> Encrypt with a public context containing purpose, target instance ARN resolved by the CLI, launch nonce and both endpoint IDs. Require the dedicated role's decrypt permission to match the context ARN against the request's `ec2:SourceInstanceArn` and require the enrollment purpose. Reject absent source context. No broader decrypt grant may bypass that check. Pin the permitted key and reconstruct context from trusted inputs before decrypting. Never put secrets in context. See [KMS context conditions](https://docs.aws.amazon.com/kms/latest/developerguide/conditions-kms.html), [instance role source](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_condition-keys.html#condition-keys-ec2sourceinstancearn) and [context logging](https://docs.aws.amazon.com/kms/latest/developerguide/encrypt_context.html). Validate this policy with two real instances sharing a role before release.

### `.specs/04-provider-port.md` → Template versions (Modify)

> Only template launches select the default template version and pass a reconciled key. Direct service launches use neither.

### `.specs/04-provider-port.md` → `RunInstances` tagging (Modify)

> Only SSH template launches require the four existing management tags and receive template tags. Service launches set Name, kleya:managed=true and kleya:transport=iroh without kleya:key or kleya:template.

### `.specs/05-bootstrap-rendering.md` → Template variables (Add)

> The service renderer takes the existing BootstrapVars with forwarding forced off, plus separate public arguments for the controller, nonce, enrollment mode, delivery parameters and verified release selection. The BootstrapVars shape stays unchanged.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Replace the transfer prerequisite and qualify the two existing render paths.

> SSH directory sync requires rsync on both ends. Service payloads travel over iroh. The service renderer honors the same Ghostty switch as the two SSH render paths.

### `.specs/05-bootstrap-rendering.md` → Override semantics (Modify)

> Legacy template rendering and passthrough remain unchanged. For service launches render the embedded setup per instance, retaining its toolchain and size checks. Pass the controller public ID, enrollment mode, public adapter parameters and unique public launch nonce. These values are public. Keep enrollment proof delivery separate from public parameters. Install the matching Linux Kleya release for the image architecture from a versioned artifact, verify against a trusted pinned digest before executing, and install the systemd unit automatically. Enable it and queue startup without blocking cloud-final. Fail closed on missing artifacts or failed verification. Never embed machine files, job contents, grants or private keys. No external terminal is installed by default.
>
> From instance creation deny all inbound connections at the provider firewall. Before package installation, stop, disable and mask the image's OpenSSH daemon and socket activation units, including applicable `ssh`, `sshd` and socket aliases. Skip SSH helper configuration. Verify again after package installation and on reboot. Fail readiness if an SSH listener remains or activation is possible. Absence of OpenSSH is valid. The firewall covers the interval before bootstrap runs. Images that require zero daemon runtime must ship with SSH disabled. No failure, recovery path or terminal adapter enables SSH automatically.

### `.specs/05-bootstrap-rendering.md` → End-to-end flow (Add)

> The template diagram describes SSH launches. Service rendering passes gzip and base64 output directly to ServiceLaunch.user_data_base64 and then RunInstances.

### `.specs/06-launch-and-connect.md` → 06 — Launch and Connect (Modify)

Replace the opening dependency claim.

> Launch and connect use CloudCompute in both modes. Only SSH depends on KeyStore.

### `.specs/06-launch-and-connect.md` → Responsibilities (Modify)

Scope steps 1–3 and 5 to SSH.

> Both modes use the same Running deadline. Only SSH uses LaunchPlan, ConnectPlan, SSH probes, grants, forwarding and exec. Service mode uses ServiceLaunch, an independent identity and a supervised remote connection.

### `.specs/06-launch-and-connect.md` → Zero-config defaults (Modify)

Replace the no-flags introduction. Label the existing defaults table and ingress statement SSH only.

> `kleya launch --ssh` uses the following defaults without further flags or a configuration file.

> After provider setup, service launches retain region, profile, AMI, naming and Running deadline defaults. Resolve type and market from flags then compute defaults. Apply defaults.spot_type to spot requests and omit spot options for on-demand. Send the selected default VPC subnet directly. Use `kleya-service` with no ingress, no keypair, no SSH probe and no public DNS requirement. Outbound access to release artifacts, iroh discovery and relays is required. The existing template, key, port 22 and tmux defaults apply only to legacy launches.

### `.specs/06-launch-and-connect.md` → `LaunchService::run` orchestration (Modify)

> This template plan, SSH dry-run line and submission sequence apply only to `launch --ssh`. Provisioning has no automatic rollback in either mode.

### `.specs/06-launch-and-connect.md` → Keypair lifecycle (Modify)

> Reconcile keys only for real SSH launches. Service planning and execution skip SSH key and template checks entirely.

### `.specs/06-launch-and-connect.md` → `ConnectService::plan` orchestration (Modify)

Scope the existing plan, argv assembly and key fallback to SSH. Move target resolution ahead of tmux validation in the diagram. Insert transport selection between those steps and restrict its default key branch to identified managed SSH targets.

> The `kleya:transport=iroh` tag selects service mode. Require management and reject any SSH key or template tag. After launch recovery, require a matching RemoteBinding for access. Missing trust on a valid service target is a trust failure. Reject malformed or duplicate transport, key or template tags and unknown transport values before filtering invalid tags. A binding with a missing transport tag fails closed. If binding lookup fails, never treat that error as evidence of absence. When the transport tag and binding are both absent, only a valid `kleya:key` or a managed instance with a valid `kleya:template` identifies legacy SSH. Preserve the explicit-ID key rule and apply default key fallback only to identified managed legacy instances without a key tag. Never use management alone as transport evidence.

### `.specs/06-launch-and-connect.md` → Key-name fallback semantics (Modify)

> Only an identified SSH target can reach key selection. A valid key tag selects its key. Without that tag, require both management and a valid template tag for default key fallback, including on explicit ID lookup.

### `.specs/06-launch-and-connect.md` → Cloud-init wait (Modify)

> The SSH probe, command and wait expression apply only to SSH. Service readiness uses authenticated cloud-init status.

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Keep the shared no-auto-attach default. Label the existing four rows and following ConnectService paragraph `launch --ssh`.

> Validate and snapshot local inputs before provisioning. Service dry-run prints `transport=iroh instance=<name> ami=<id> type=<type>` and returns without creating identities, binding sockets or mutating cloud state. On a real launch acquire the controller lock and resolve any interrupted submission first. Then validate delivery prerequisites for secret mode, prepare the identity and generate the launch nonce. Before submission privately journal the nonce, controller, enrollment parameters and verified provider context. Submit the request, persist the pending binding for the returned ID, then wait for Running and print the instance record.
>
> After an interrupted submission check the journal under the controller lock on the next real service launch or service access in that context. Query `instances_by_launch_nonce` before new submission or enrollment. Recover only a single matching live managed service instance. Commit its pending binding only if absent. Preserve any matching binding already committed. Report the recovered ID and stop a new launch with Io (74) before creating a second box. For missing, ambiguous or conflicting evidence report the unresolved launch and refuse to retry automatically. A definitive provider refusal before creation clears the failed submission journal. Clear the journal after binding commit or confirmed termination of the uniquely matched instance. If the binding cannot be persisted, report the known instance ID for termination and deny enrollment. Never adopt an unbound instance by name.
>
> After a successful launch without requested readiness print the applicable hints and return. A later command completes pending enrollment. Never resume a machine change, job or attachment from the launch journal.
>
> Machine settings, jobs, `--wait-bootstrap` and `--connect` require authenticated readiness. Reject `--no-wait-bootstrap` with these options. Use one connection across the requested stages. Wait up to 900 seconds after Running for enrollment and a successful cloud-init status reported by the service. Apply machine settings, run the job and open the shell in that order, skipping omitted stages. Stop on failure. Cancellation leaves the instance running and preserves confirmed settings. Standalone work uses the same trust and readiness checks with a fresh 900-second deadline starting at invocation. Enrollment and revocation perform only their own trust exchange within that deadline. For a local terminal adapter the child owns readiness.

### `.specs/06-launch-and-connect.md` → Terminate (Add)

> Submission alone does not prove termination. Invalidate attempts on observed shutdown, close active sessions and remove the matching binding only after authoritative termination confirmation. Recheck on later lookup. A failed lookup never authorizes reuse.

### `.specs/06-launch-and-connect.md` → Assumptions and open questions (Modify)

Scope the public DNS assumption and existing key, probe, wait opt-out and exec decisions to SSH. Replace the no-state decision.

> *Selection and trust.* **Kept provider lookup authoritative and stored service trust locally.** A binding cannot select an instance by itself.

### `.specs/11-credentials-and-sso.md` → Profile and region resolution (Add)

> Local service operations use the same resolved SDK settings as provisioning. During dispatch verify the actual account through STS GetCallerIdentity before accessing service trust records. Never infer it from a profile name. Bind the selected region and account to the exact instance. The service uses its own workload identity for secret delivery and never receives operator credentials.
>
> For new AWS secret launches use operator-supplied `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN`. Validate the key region and both accounts. Pin the key ARN as RemoteBinding.delivery_key for pending secret enrollment. Pass the profile ARN to the launch adapter as setup configuration. The service reconstructs its ARN from trusted workload metadata. Fingerprint enrollment and paired connections require neither variable, KMS access nor an enrollment role. SSH session presets remain independent.

### `.specs/12-remote-service.md` → Enrollment (Add new page)

Create `# 12 — Remote service` with the standard Draft header, merge date, owner Ant Stanley and repo-wide scope. Use the following headings and include the examples.

> Generate independent durable iroh keypairs on the controller and box. Store private keys in owner-only files within private directories and persist across reboot. Supply the controller public ID at launch. Record a pending RemoteBinding with a unique random 32-byte nonce encoded as 64 lowercase hex digits and the returned provider resource identity. The box dials only the pinned controller. Its first connection is restricted to enrollment.
>
**Automatic enrollment**

> 1. Persist the pending binding before accepting enrollment. No live credential is needed while the controller is offline. A later CLI invocation can finish enrollment after verifying that the same managed resource still exists.
> 2. On first contact validate the pending target and nonce. Generate a fresh 32-byte cryptographically random secret and independent 32-byte challenge. Seal the secret for the recorded target through EnrollmentProvider. Send only the envelope and challenge over the pinned controller connection. Never put a secret in user data, tags, argv, configuration, durable binding records, tracing or diagnostics.
> 3. The service opens the envelope and returns HMAC-SHA-256 keyed by the secret over a canonical transcript (each field prefixed by its four-byte big-endian length, label as UTF-8 and all other fields as raw bytes) of protocol label `kleya/enroll/1`, launch nonce, controller ID, service ID and challenge. Derive endpoint IDs from the authenticated connection and local identity. Never sign caller-supplied substitutes. Verify in constant time on that same connection.
> 4. Permit one active challenge per pending binding. Expire it after 60 seconds using a monotonic clock. On timeout, disconnect, cancellation or invalid proof, discard the challenge and clear transient secret material. Rate-limit retries and require a new secret and challenge. Never accept replies from earlier attempts. The deadline starts at issuance, independent of box boot time or how long the CLI was offline.

**Explicit fingerprint enrollment**

> Obtain the service's SHA-256 fingerprint of its raw public endpoint key through an independent trusted channel, such as a direct machine console running `kleya service fingerprint`. Compare all 64 hex digits to the authenticated peer's key for the selected pending launch. Never trust a fingerprint learned solely from that connection. Reject mismatches and missing evidence. Selecting the manual path explicitly invalidates any live automatic challenge and persists fingerprint mode on the pending controller record before comparison. On mismatch remain pending in fingerprint mode. A box configured for secret delivery can accept a manual commit only from its pinned controller. A fingerprint launch never accepts automatic pairing. No failure switches modes automatically.

**Commit and reconnect**

> For both methods the controller atomically persists the paired binding with the verified service ID and successful method before sending commit. The box persists that decision before acknowledging. Dispatch work only after confirmation. A returning pinned controller can repeat the same commit idempotently if either message was lost. Clear the one-time secret on both ends. If the acknowledgement is lost, only the pinned peer may resume. Reject competing peers, replayed proofs and changes to a pinned identity. Reconnects require no enrollment adapter or new secret. Termination invalidates pending attempts and active sessions. Revoke applies to paired instances. Public nonces, tags and first contact alone never establish trust.

> The service resolves the controller by public ID using [iroh address lookup](https://docs.rs/iroh/latest/iroh/address_lookup/index.html) and dials it with ALPN `kleya/remote/2`. Both ends must be built from the same revision. Nothing is negotiated and no earlier protocol is accepted: an end that offers another ALPN is refused in the handshake before any stream opens, and a frame that lacks a field or carries an unknown one is refused. A change that an end of another revision could misread takes a new ALPN. A service refused this way keeps retrying, and an invocation waiting for it ends at its readiness deadline. Within one ALPN each end announces its build revision before anything else on the control stream. The revision is the commit the binary was built from, twelve hexadecimal digits, followed by `-dirty` when the sources under `crates/`, `Cargo.toml` or `Cargo.lock` differ from it, or `v` and the package version where the sources are not a checkout of this repository. A build script records it and needs no network. The announcement is one byte of length from 1 to 64 and that many printable ASCII bytes. It is not a frame and its encoding never changes, so that every later revision can read it whatever its frames have become. The service sends it with its greeting and the controller ahead of its first frame, so it adds no round trip. A controller that reads a revision other than its own from the service it waits for closes the connection with application code 3 and its own revision as the reason, and ends the invocation with exit status 74 and a message that names the instance, both revisions and the remedy. The service it waits for is, for a paired record, the dialer whose endpoint ID the transport authenticated as the recorded service, whether or not its greeting frame can be read. For a record not yet paired it is a dialer whose greeting frame can be read and names the record's instance and launch nonce. Those two values are not secret from anyone who can read the box's launch parameters, and such a dialer can already end an enrollment by failing its fingerprint or proof, so this gives it nothing new. Every other dialer is passed over as before, whatever it announces, and stays subject to the same limits on held dials and greetings. The service logs the controller's revision when it differs, from the announcement or from the close reason. Through the local daemon the refusal returns on the local socket with the service's revision. An invocation also sends the daemon its own revision, and a daemon built from another refuses the lease with its revision, so that no session parked by an earlier build is used: the operator stops the daemon. `KLEYA_ALLOW_REVISION_MISMATCH=1` makes an invocation go on with a service of another revision whose greeting it can read, and print a warning each time. It exists because a box takes a new service only through a command. A session made on that word is refused to an invocation without it for as long as it answers a probe. Once it is silent the daemon closes it and the invocation takes the next dial. The override does not apply between an invocation and the daemon. The service names its run in its greeting. Publish relay hints only to discovery. Permit direct paths and relay fallback. Discovery and relay operators may see metadata. Verify both authenticated endpoint IDs, protocol version, instance ID and a fresh operation ID before accepting data. Reject early data and duplicate starts. A service remembers the last 4096 operation IDs it began across connections for as long as it runs, and closes a session that offers one again. An invocation admits only its selected instance. Retry connection with jittered exponential backoff from one to five seconds, keeping jitter at the ceiling, including after reboot or controller exit. No automatic job replay. The service keeps retrying while enabled. The controller sends its readiness check and its first start together and reads the readiness reply before it sends that operation's payloads or opens its streams. The service answers the check first and runs nothing while not ready, so a box that is not ready ends the session without starting the operation. Each controller admission window ends at its readiness deadline. The deadline bounds admission and readiness only. It never cuts short an admitted job or interactive session.
>
> Send heartbeats every 10 seconds and treat 30 seconds of silence as disconnection. Reconnect restores availability only. If a started operation loses its final acknowledgement, report outcome unknown without retrying it. Report the operation and instance IDs. Revoke persists a disabled state on the box before acknowledging. The CLI records revocation on receipt and closes the connection. Offline revocation is unconfirmed. If the controller key is lost or compromised, terminate and replace affected boxes through the provider. Remove bindings after confirmed termination. Do not clone enrolled identity state into images.

### `.specs/12-remote-service.md` → Machine settings (Add)

Example `machine.json`

```json
{
  "version": 1,
  "cwd": ".",
  "env": {"EDITOR": "vim"},
  "files": {".config/example/settings.json": "{}\n"},
  "terminal": {"name": "rex", "launch": ["rex", "new", "--json", "--shell=none", "--"], "result": "rex-json"}
}
```

> RemoteMachine is a full replacement. Unknown fields fail validation. Omitted cwd means home, env and files default to empty, and missing or null terminal means none. Validate the machine cwd as an existing directory within home before committing. Limit the document to 1 MiB. Reject duplicate keys and NULs. Treat file keys as home-relative and require a literal `.config/` prefix. Resolve managed files beneath the development user's `.config/` directory only, excluding Kleya state. Reject absolute paths, traversal, symlinks and unmanaged collisions. Stage privately, check existing managed file digests for local edits and reject conflicts. Replace files with owner-only permissions and remove omitted, unchanged managed files. Journal writes and recover or roll back interrupted changes before serving work. Activate the revision by content digest after success. Reapplying the same content is a no-op when files match. Persist across disconnect and reboot. Changes apply to subsequent starts. A failed job leaves the machine revision active.
>
> A TerminalAdapter in machine settings runs on the box. It names a remote executable and literal launch prefix. Append the requested program and arguments as separate argv elements. Selection alone does not execute an installer. An optional setup script in the launch job can install the selected terminal before first use. Validate availability at session creation. Support a one-line session reference on stdout or a Rex JSON result. A wrapper can translate other interfaces. Never run a configured prefix through a shell.

> `--local-adapter FILE` selects a trusted local TerminalAdapter for this invocation, overriding any remote terminal. Keep the adapter file on the controller. Apply the machine JSON parsing rules and 1 MiB limit to this standalone TerminalAdapter. Only the operator can select a local executable. Never use a remote response, machine file or job to supply a local launch prefix. Append the absolute path of the local Kleya executable and a `remote harness --pty` invocation pinned to the resolved provider context and instance ID, followed by `--` and the operator's argv. The terminal runs locally and the harness runs remotely. The parent passes the immutable ID, resolved provider, region and profile selection, and the expected account via a local check in the child. Reject account drift before opening the endpoint. Pass the expected account in the child environment as `KLEYA_EXPECTED_ACCOUNT`, never as a replacement for provider verification. The parent validates the target but leaves endpoint binding and the controller lock to the child. Local session creation acknowledges only the terminal launch. Report subsequent connection errors in that terminal. Closing the attached bridge triggers normal disconnect cleanup.
>
> Example `desktop.json` for an operator-supplied wrapper accepting a literal command and returning a session reference

```json
{"name":"desktop","launch":["/usr/local/bin/kleya-terminal-wrapper","--"],"result":"line"}
```

### `.specs/12-remote-service.md` → Job execution (Add)

Example `dev.json`

```json
{
  "version": 1,
  "cwd": ".",
  "env": {"RUST_BACKTRACE": "1"},
  "script": "prepare.sh",
  "commands": [["cargo", "check"], ["cargo", "test"]]
}
```

> RemoteJob is a separate UTF-8 JSON file. Read a regular script relative to the local job file, rejecting absolute paths, symlinks and traversal outside that directory. Push the snapshot and optional script bytes. The service never dereferences a local script path. Limit JSON to 64 KiB and script to 1 MiB. Reject duplicate keys, unknown fields, invalid UTF-8 and NULs. Verify declared lengths and SHA-256 digests of machine, job and script payloads before applying them. Both ends enforce the same schema and limits.
>
> An omitted job cwd inherits the active machine cwd, or home when unset. Resolve cwd beneath the account home and require an existing directory. Reject absolute paths and parent or symlink escapes. Start with HOME, USER, LANG and a tool PATH including user-installed tools. Do not inherit controller, SSH, AWS or session credentials. Use non-secret settings. Run the script from a private temporary file with `/bin/bash -e`, then execute RemoteArgv entries in order. Close stdin for every job step, including the script. Each step starts with the same resolved cwd and environment. Files persist, shell exports do not. Stop at the first failure and clean up staged inputs. Standalone processes inherit machine defaults.

### `.specs/12-remote-service.md` → Process I/O and terminals (Add)

> Negotiate the requested mode before spawning. Use a reliable bidirectional control stream for metadata, readiness, EOF acknowledgements, resize, cancellation and final status. Use separate ordered streams for each direction of child data. Frame control messages with a four-byte big-endian length and UTF-8 JSON capped at 64 KiB. Transfer file and process bytes on dedicated streams identified by role. Reject unexpected roles, duplicate streams, oversized lengths and invalid state transitions. Bound queued data to 256 KiB per channel and backpressure each independently. Control stays responsive under output load. Both ends advertise a QUIC stream receive window of 64 MiB, in place of the transport's default of 1.25 MB that caps one stream near 130 Mbit/s at 75 ms of round-trip time, and allow 128 MiB of unacknowledged data per connection. These windows are transport memory apart from the 256 KiB queues: a reader that stops reading can leave up to 64 MiB per stream waiting at its end. Both ends also advertise a connection receive window of 136 MiB, two full streams and room for control frames and heartbeats, so that a peer cannot leave more than that unread by opening more streams. Keep the transport's default congestion controller. The service gathers program output into writes of up to 256 KiB and flushes whenever the program has nothing more ready. A pipe-mode `exec` or `harness` asks for zstd unless the operator sets `KLEYA_NO_COMPRESSION=1`: stdin, stdout and stderr are then each one standard zstd frame at level 1. The sender flushes a block whenever its source has nothing more ready, so a line is never held back, and a stream that ends before its frame does is an error. A reader refuses a frame that declares a window above 8 MiB. PTY sessions, shells, job steps and uploaded documents are not compressed.
>
> In pipe mode, pump local stdin into child stdin and drain stdout and stderr concurrently as opaque bytes. Input FIN closes only child stdin. Preserve per-channel order, including partial lines and non-UTF-8 bytes. Drain both outputs through FIN before returning the final status. In PTY mode require a local terminal, forward its initial size, TERM, resize events and keystrokes, and restore terminal state on every exit path. The PTY merges stdout and stderr. Ctrl-C in raw mode reaches the foreground terminal process.
>
> On explicit cancellation or loss of the controller terminate the attached process group, allow five seconds for exit, then kill and reap remaining group members. Cancel pending job steps. This is lifecycle management for cooperative programs, with no guarantee against deliberate daemonization.
>
> With no terminal adapter, shell and harness work directly and `remote terminal` reports that no adapter is configured. Selecting an adapter never intercepts direct harness streams. For [Rex](https://www.superlogical.com/rex/docs/what-is-rex), parse the session ID from the creation result. For other terminals such as cmux or herdr, a compatible adapter or wrapper must exist on the target platform. No built-in compatibility is assumed. Apply machine cwd and environment on the remote side only. Require a successful creation acknowledgement within 30 seconds, with at most 64 KiB of adapter output and one nonempty reference free of control characters. Creation success does not imply program success. The terminal owns the resulting session and determines how to resume or close it. Kleya does not kill detached sessions on disconnect, promise survival across reboot or emulate separate stderr from a PTY.

### `.specs/12-remote-service.md` → File copy (Add)

> Copy one regular file per operation, from the box or to it, through the same admission as every other operation: the selected instance, its trust record, the pinned identities and a readiness check. Nothing else opens a path to a file. The box opens files as the development user. A relative path starts in the directory a standalone command starts in, `~` and a leading `~/` name the development home and an absolute path is used as given. Follow symlinks as a program run there would. Refuse a source that is not a regular file without blocking on it. A copy reaches nothing that a command from the same operator could not.
>
> The controller sends one `Start` with `Fetch` (box to controller) or `Store` (controller to box). The box answers `File` with the source size, permission bits and starting offset once it has opened the source or staged the destination, or rejects the request without opening a stream. The sender writes the bytes to one dedicated stream with role 7 for a fetch and role 8 for a store. The stream is one zstd frame unless the operator set `KLEYA_NO_COMPRESSION=1`, as for a program's pipes, and the request says which. Lengths, offsets and digests always describe the file's own bytes. A compressed stream that ends before its frame does is a failed transfer. After the last byte it reports `Sent` with the byte count and the BLAKE3 digest of the whole file on the control stream. The box then answers `Finished`. Each end moves 256 KiB pieces with at most four queued, so memory does not grow with the file. The transport may hold up to its stream window of 64 MiB more at a receiver that has stopped reading. There is no size limit. The local daemon relays the stream like any other and counts it against its eight streams per invocation.
>
> The receiver writes a temporary file in the destination directory, hashes what it writes and compares count and digest with `Sent`. Only on a match does it set the source's permission bits (none above 0777, no ownership or timestamps), sync the file, give it its final name and sync the directory. A mismatch, a lost connection or cancellation removes the temporary file and leaves the final name as it was. Refuse an existing destination before any transfer unless forced, and again at the final step if it appeared meanwhile. A forced copy replaces it with one rename, which replaces a symbolic link rather than the file it names. A destination that is a directory receives the file under its source name.
>
> With `--resume` a copy from the box stages in `DEST.kleya-part` and leaves that file in place when the connection is lost or the command is cancelled. The next attempt opens, checks and locks the partial file before it connects, and reads it only once the session is admitted and ready, so a refused session costs no hashing. The hashing runs off the runtime thread and stops within one piece when the command is cancelled, leaving the partial file as it was and unlocked. The attempt then sends the length and BLAKE3 digest. The box continues from that offset only if its own leading bytes have the same digest and otherwise starts from the first byte. The final comparison always covers the whole file, and a failed comparison removes the partial file. Hold an exclusive lock on the partial file for the length of the copy and refuse one that is locked, owned by another user or no longer the file of that name, so that two copies never append to the same bytes. Copies to the box do not resume.
>
> A source that changes while it is read is copied as read. The digest proves that what arrived is what was sent, not that it is a snapshot. A failed read on the box ends the stream and the reason follows on the control stream. The controller reports that reason also when the stream was compressed and so ended inside its frame. A failed write on the box stops the receiving stream at once and the reason follows on the control stream. The controller reads the control stream for the whole of a transfer to the box. It stops sending when the reason arrives or when the stream is stopped under it, in which case it waits for the reason and reports that, never the stopped stream. A file small enough to be sent whole before the box refuses it has its `Sent` on the way by then. The box discards a `Sent` that directly follows a refused upload instead of ending the session on it, so the reason still arrives. The local daemon relays the stop by closing its socket to the command without reading on, and keeps the session only to carry the reason. Refusals known before the transfer (an existing destination, a missing or unwritable directory) are answered before the stream is opened, so no bytes are sent for them. A copy that failed on the box ends its session. A service takes a pushed executable only on a connection of its own, between sessions, so no copy is in progress when it gives way: the session of a copy has ended by then, its temporary file is removed and its writer has finished. A copy whose session is cut for that or any other reason fails as a lost connection, and a download with `--resume` keeps its partial file. Temporary files are named `.kleya-copy-` and six random characters, which the sweep of `.kleya-update-` files beside the service executable never matches. A copy from the box changes nothing there, so an interrupted one reports no unknown outcome. An interrupted copy to the box does.
>
> A copy is started like every other operation, with its `Start` sent behind the readiness check. A fetch carries no stream from the controller and changes nothing on the box. The service therefore never counts it as begun, and serves it again when a controller that gave up a silent session offers the same start to the next one. The controller offers a fetch to that next session even when it names another service run, where any other start would be reported as of unknown outcome: whichever run was offered the fetch only read a file, and a resumed fetch had not been sent at all. A store begins when its stream arrives, which the controller opens only after it has read `File` on that session. A start that reached a session the controller then gave up has staged a temporary file at most, which the end of that session removes, and is accepted again. A resumed fetch is the one request that is not sent ahead of the readiness answer: its request holds the digest of the partial file, which is read only for a session that has answered.
>
> The two requests, two frames and two stream roles are part of protocol `kleya/remote/2`, and both ends are built from the same revision. A service or local daemon of another revision is refused by name when the connection is made. An operator who connects anyway with `KLEYA_ALLOW_REVISION_MISMATCH=1` to a service that predates file copy sees it end the session on the request. The controller cannot tell that from a lost connection. It reports that the session ended before the box accepted the copy and that a box or local daemon that predates file copy must be updated, and exits with Io (74). It never waits for a reply that cannot come.

### `.specs/12-remote-service.md` → Assumptions and open questions (Add)

**Assumptions**

> The development account, installed software and submitted jobs share one trust boundary. An operator using manual enrollment has an independent way to verify the service key.

**Decisions**

> *Process lifetime.* **Separated service, attached child and terminal session lifetimes.** Reconnecting restores access without replaying work.
>
> *File copy transport.* **A request and one dedicated stream on the admitted session, verified with BLAKE3.** Content-addressed transfer with iroh-blobs was measured and set aside. See Decisions below.

**Open questions**

> (None at this stage.)

### `.specs/canonical-types.schema.json` → `$defs` (Add)

> ServiceLaunch, RemoteBinding, RemoteMachine, RemoteJob, RemoteArgv and TerminalAdapter describe service requests and state. Existing SSH request shapes stay unchanged.

### `.specs/canonical-types.schema.json` → `$defs` (Modify)

> ManagementTagKey includes the service transport key. ExitCode describes Kleya’s own categories. Child status passes through separately.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

> Preserve provisioning and legacy SSH codes. Map invalid options or input documents, unknown or conflicting transport evidence, missing required TTY or absent terminal selection to ConfigInvalid (2), unmanaged service targets to UnmanagedInstance (9), failed bootstrap or readiness timeout to CloudInitFailed (8), cancellation to Cancelled (130) and provider errors to Adapter (70). Missing trust, pairing rejection, busy controller, transport, staging, adapter execution and spawn failures use Io (74). An explicit rejection takes precedence over timeout. Expiry of the overall readiness wait uses 8, while standalone enrollment or revocation timeout, unknown operation outcome and terminal adapter timeout use 74.
>
> For copy, a missing, unreadable or non-regular source, a missing or unwritable destination directory, a partial file held by another copy, a failed verification, a lost connection and a box or local daemon that predates file copy use Io (74). An existing destination without `--force` and a malformed pair of paths use ConfigInvalid (2).
>
> Apply and launch job failures use Io (74) with step and child status when available. Foreground exec, harness and service shells (including launch attachment) pass through child exit status or 128 plus signal number. Omit argv, environment, files and pairing material from diagnostics.

### `.specs/08-testing.md` → Regression coverage (Modify)

Qualify the existing SSH checks.

> Compare `launch --ssh --connect` with `launch --ssh --connect --no-wait-bootstrap` for the two SSH probes. Use `--ssh` for legacy launches in template, key, forwarding and session tests.

> - Launch without an SSH executable, key, public DNS or ingress. Verify masked daemon and socket units, no SSH listener after reboot, explicit legacy opt-in, no SSH calls, service installation, artifact verification, separate identities, correct ordering and no dry-run side effects. Retain legacy template and SSH regression suites.
> - Exercise first enrollment after CLI exit, expired or replayed proofs, competing enrollments, wrong launch bindings, mismatched peers, revocation, service reboot, local restart, relay fallback, lost acknowledgement and zero automatic replays.
> - Delay first contact until long after launch, then check expiry at 60 seconds from issuance. Test secret redaction, fresh challenges, transcript substitution, concurrent proofs, crash before and after commit, and reconnect with delivery disabled. Test independent fingerprint match and mismatch, no implicit downgrade, and manual launch without a key or role. Confirm the AWS adapter rejects decryption by a different instance sharing the same role and rejects missing or altered context.
> - Test machine rollback after interrupted writes, conflicts, omitted files, path escapes, persistence and job overrides. Verify first-failure behavior, input limits, cleanup and redaction. Exercise no terminal, local and remote fixture adapters, lock handoff, rejection of remote-supplied local commands and malformed responses.

> - Copy binary, empty and multi-chunk files in both directions over loopback iroh, directly and through the local daemon. Compare bytes, digest and permission bits. Cover a missing, unreadable, directory and FIFO source, an existing destination with and without force including one that appears mid-copy, an unwritable destination directory, a wrong digest, a connection lost mid-copy in both directions and with and without resume, a stale partial file, a partial file held by another copy, a partial file left unread when the session is refused, cancellation while a partial file is hashed, a wrong digest and a short stream on the box, a download and a resumed download offered to a parked session that went silent and served by the next dial of the same or of a restarted service, an upload that is not repeated to a restarted one, a download lost or cancelled without a report of unknown outcome, the compression flag of a request in both directions, a stopped upload whose command is idle at the relay, a download started twice under one operation ID, an upload that begins only with its stream and only once, a download the box cuts short, the names of staged files against the update sweep, a write that fails on the box part way through an upload directly and through the local daemon, with a bound on the bytes read from the source, the reason reported and the next command working, the same refusal for a file sent whole before the box refuses it, mode bits above 0777 from either end, a peer that ends the session on the request, and reuse of the parked session after copies in both directions.
> - Check lost launch responses, binding write failures, journal recovery without resubmission, subnet-scoped group checks, spot and on-demand request shapes, secret readiness without a prompt, termination confirmation, account drift, missing and conflicting transport evidence, manual recovery after failed proof, machine cwd inheritance, service dry-run output, child status outside ExitCode and adapter timeouts. Capture help, prompts, stdout and stderr under the terminal design checks.
> - Check that an end offering another ALPN is refused in the handshake and that a frame without a field or with an unknown one is refused. Check that the revision announcement keeps its encoding and is told apart from a frame and from a lost connection. Check, directly and through the daemon, that the paired service announcing another revision ends the invocation within seconds with both revisions in the message even when its greeting frame cannot be read, that it is told the controller's revision, and that another dialer announcing another revision with the service's own greeting does not end the invocation. Check that an unpaired record goes by the instance and nonce in the greeting, that a session made under the override is refused to an invocation without it while it answers and gives way to the next dial once it is silent, and that a daemon refuses an invocation of another revision. Round-trip binary data through compressed pipes, reject a truncated frame, and deliver a flushed line before the stream ends. Check that a peer cannot leave more unread than the connection window by opening more streams, that a frame declaring a large window is refused, and that a line of input or output is sent before more follows. Check that the greeting names the service run, that a greeting naming none is refused, and that only `KLEYA_NO_COMPRESSION=1` or a PTY turns compression off. Check that the first start travels ahead of the readiness reply, that a box which is not ready receives no payload and runs nothing, that a silent parked session gives way to the next dial with the same operation ID, that the start is not repeated to a restarted service, that a service refuses an operation ID it has already begun on an earlier connection, that it accepts one whose controller left before sending a stream, that no program starts before its input stream arrives, and that a program which cannot start is reported as that through compressed streams.
> - Drive a fixture harness with binary input, delayed output after EOF and simultaneous stderr larger than the queue. Verify exact bytes, status, resize, terminal restoration and disconnect cleanup. Exercise a real Linux Rex session surviving CLI exit, then explicitly clean it up. Test missing binaries and unsupported architectures.

### `.specs/08-testing.md` → Acceptance checks beyond the current fixtures (Modify)

> Orphan recovery parses `launch --ssh --regenerate-key --dry-run`. Without `--ssh` reject regeneration before provisioning.

### `.specs/08-testing.md` → Snapshot tests (`insta`) (Modify)

> The two existing snapshots cover SSH template rendering. Exercise service rendering separately with fixed public inputs and both Ghostty settings.

## Type changes

Fold these Draft 2020-12 definitions into the same schema document. Replace only ManagementTagKey and ExitCode. The remaining six are new. ServiceLaunch carries the public nonce directly for provider retries. Render that same nonce, enrollment mode and public controller ID into the encoded bootstrap. Include spot_type exactly when market is spot. Byte limits, filesystem checks and process behavior are runtime constraints. RemoteArgv also applies to standalone commands.

```json
{
  "$defs": {
    "ManagementTagKey": {
      "type":"string", "description":"Management tag keys across both launch modes.",
      "enum":["Name","kleya:managed","kleya:template","kleya:key","kleya:transport"]
    },
    "ExitCode": {
      "type":"integer", "description":"Kleya status categories excluding child and SSH status passthrough.",
      "enum":[0,1,2,3,4,5,6,7,8,9,10,70,74,130]
    },
    "ServiceLaunch": {
      "type": "object", "additionalProperties": false,
      "required": ["nonce","enrollment","instance_name","ami_id","instance_type","subnet_id","group","market","user_data_base64"],
      "if":{"properties":{"market":{"const":"spot"}}},
      "then":{"required":["spot_type"]},
      "else":{"not":{"required":["spot_type"]}},
      "properties": {
        "nonce":{"$ref":"#/$defs/RemoteBinding/properties/nonce"},
        "enrollment":{"enum":["secret","fingerprint"]},
        "instance_name": {"$ref":"#/$defs/InstanceName"},
        "ami_id": {"$ref":"#/$defs/AmiId"},
        "instance_type": {"type":"string","minLength":1},
        "subnet_id": {"$ref":"#/$defs/SubnetId"},
        "group": {"$ref":"#/$defs/SecurityGroupId"},
        "market": {"$ref":"#/$defs/MarketKind"},
        "spot_type": {"$ref":"#/$defs/SpotType"},
        "user_data_base64": {"type":"string","minLength":1}
      }
    },
    "RemoteBinding": {
      "type":"object", "additionalProperties":false,
      "required":["provider","account","region","instance","nonce","controller","service","enrollment","state"],
      "properties":{
        "provider":{"type":"string","minLength":1}, "account":{"type":"string","minLength":1}, "region":{"type":"string","minLength":1},
        "instance":{"type":"string","minLength":1}, "nonce":{"type":"string","pattern":"^[0-9a-f]{64}$"},
        "delivery_key":{"type":"string","minLength":1,"description":"Public delivery key identifier pinned for AWS pending secret enrollment."},
        "controller":{"type":"string","minLength":1}, "service":{"type":["string","null"],"minLength":1},
        "enrollment":{"$ref":"#/$defs/ServiceLaunch/properties/enrollment"},
        "state":{"enum":["pending","paired","revoked"]}
      },
      "allOf":[{
        "if":{"properties":{"provider":{"const":"aws"},"state":{"const":"pending"},"enrollment":{"const":"secret"}}},
        "then":{"required":["delivery_key"]}
      }],
      "if":{"properties":{"state":{"const":"pending"}}},
      "then":{"properties":{"service":{"type":"null"}}},
      "else":{"properties":{"service":{"type":"string"}}}
    },
    "RemoteMachine": {
      "type":"object", "additionalProperties":false, "required":["version"],
      "properties":{
        "version":{"const":1}, "cwd":{"$ref":"#/$defs/RemoteJob/properties/cwd"},
        "env":{"$ref":"#/$defs/RemoteJob/properties/env"},
        "files":{
          "type":"object",
          "propertyNames":{"pattern":"^\\.config/[^\\u0000]+$"},
          "additionalProperties":{"type":"string","pattern":"^[^\\u0000]*$"}
        },
        "terminal":{"anyOf":[{"type":"null"},{"$ref":"#/$defs/TerminalAdapter"}]}
      }
    },
    "TerminalAdapter": {
      "type":"object", "additionalProperties":false, "required":["name","launch","result"],
      "properties":{
        "name":{"type":"string","minLength":1,"pattern":"^[^\\u0000]+$"}, "launch":{"$ref":"#/$defs/RemoteArgv"},
        "result":{"enum":["line","rex-json"]}
      }
    },
    "RemoteArgv": {
      "type": "array", "minItems": 1, "maxItems": 256,
      "prefixItems": [{"type": "string", "minLength": 1, "pattern": "^[^\\u0000]+$"}],
      "items": {"type": "string", "pattern": "^[^\\u0000]*$"}
    },
    "RemoteJob": {
      "type": "object", "additionalProperties": false,
      "required": ["version"],
      "anyOf": [{"required": ["script"]}, {"required": ["commands"]}],
      "properties": {
        "version": {"const": 1},
        "cwd": {"type": "string", "minLength": 1,"pattern":"^[^\\u0000]+$"},
        "env": {
          "type": "object", "propertyNames": {"pattern": "^[A-Za-z_][A-Za-z0-9_]*$"},
          "additionalProperties": {"type": "string", "pattern": "^[^\\u0000]*$"}
        },
        "script": {"type": "string", "minLength": 1,"pattern":"^[^\\u0000]+$"},
        "commands": {
          "type": "array", "minItems": 1, "maxItems": 64,
          "items": {"$ref": "#/$defs/RemoteArgv"}
        }
      }
    }
  }
}
```

## Implementation notes

1. Branch before template planning at `crates/kleya-core/src/commands/launch.rs:52`. Add provider operations beside `crates/kleya-aws/src/ec2.rs:255`. Exercise enrollment against a provider fake with opaque resource IDs and no cloud console. Keep current EC2-specific resource validation in the launch adapter and independent of RemoteBinding.

2. Extend `crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2:1` and renderer snapshots. Keep shell tracing away from job contents. Test the unit after cloud-final on both Linux architectures.
3. Add service dispatch in `crates/kleya-cli/src/main.rs:11`, CLI options at `crates/kleya-cli/src/clap_args.rs:42` and transport routing before attachment setup at `crates/kleya-cli/src/dispatch.rs:60` and `crates/kleya-cli/src/dispatch.rs:117`. Keep SSH session grants independent.
4. Verify iroh endpoint lookup with a returning macOS controller, and validate Rex creation against a pinned Linux release. Document legacy selection, new permissions and recovery in release notes.

## Merge plan

1. After acceptance, implementation and verification, mark Implemented. Apply each marked block and update page dates. Retain unaffected text. Create `12-remote-service.md` from its five blocks. Link its Detail pages row and the spec README entry with relative path `12-remote-service.md`.
2. Add the six new definitions and replace ManagementTagKey and ExitCode in the canonical schema. Validate the examples and rejection fixtures.
3. Mark this proposal Merged with its merge date, move it to `changes/merged/`, update its relative canonical links from `../` to `../../`, and move the README link to Merged with the archived path.

## Assumptions and open questions

### Assumptions

- The operator trusts the cloud account, image, development account, configured adapters and submitted jobs.
- Harnesses and selected terminal tools are installed and authenticated independently.

### Decisions

- *Lifetime.* **Persistent systemd service.** The box reconnects to a returning CLI without SSH.
- *Harness.* **Direct process supervision.** Pipes and PTYs support automation and interactive use.
- *Configuration.* **Persistent machine settings plus per-job overrides.** Job changes cannot silently rewrite the active machine revision.
- *Installation.* **Install Kleya automatically.** Terminal integration is optional and extensible. Rex is one example. Direct execution needs no terminal package.
- *Default transport.* **SSH is off by default.** Legacy provisioning requires `--ssh`.
- *Terminal location.* **Support local and remote adapters.** Only locally trusted configuration may start desktop programs.
- *Enrollment.* **Single-use secret by default, explicit fingerprint verification as an alternative.** Issue the proof only when the CLI is online. Provider adapters handle protected delivery. Both methods pin the same durable identities.
- *File copy.* **A request and one dedicated stream on the admitted session, verified with BLAKE3 and placed atomically.** iroh-blobs 0.105.0 was evaluated and set aside. It resolves against iroh 1.7.0 and passes `cargo deny check`, but adds 50 packages and 6.0 MB (13%) to the stripped x86_64 Linux binary. It serves from a content store that must import and hash the whole file before the first byte moves, and its file store needs a multi-threaded runtime. The requester opens the stream under a second ALPN, where the box only dials out, and the request would have to run in the local daemon that owns the connection, moving file I/O out of the CLI. Its verified streaming and resume are not needed for one file on an authenticated session: a whole-file digest and a prefix check give both. The digest is BLAKE3, hashed in one pass on one thread as the bytes are read or written. The `blake3` crate was already in the dependency graph through iroh. Its saved state continues a resumed copy from the verified prefix. Check a copy with `b3sum`. Payload digests of documents and scripts, enrollment and fingerprints stay SHA-256. On the test host one thread hashed 5.3 GB/s with BLAKE3 against 1.8 GB/s with SHA-256. The crate's `rayon` and `mmap` features were measured and left off: 32 threads over a memory map hashed a cached 10 GB partial file in 0.2 s against 2.7 s, but they add five packages, start a thread pool in a process that otherwise runs one thread, cannot be stopped between pieces on cancellation, and gain nothing when the file must come from disk.
- *Copy compatibility.* **Part of `kleya/remote/2` without negotiation.** Both ends are built from one revision and say so when they connect, so nothing about copy is negotiated.
- *Copy and repeated starts.* **A fetch is never remembered as begun; a store begins with its stream.** A fetch has no stream from the controller to wait for. Counting it as begun on arrival would refuse the retry after a silent session and lose a copy that changed nothing. Running it twice only reads the file twice.
- *Copy compression.* **zstd by default with the same opt-out as program pipes.** One rule for every byte stream a command moves.

### Verification

On 2026-12-14, ARM64 and x86_64 Amazon Linux 2023 instances enrolled through the same restricted role in eu-west-1. Only the intended instance could decrypt the KMS fixture. Both rejected missing and altered context. The service reconnected after reboot with SSH disabled on both architectures. The x86_64 box also ran a persistent Rex 1.0.1 session. The live exercise used Linux revision `7ea6255a` before the independent review fixes.

On 2026-12-15 file copy ran between x86_64 Amazon Linux 2023 instances, the controller in eu-west-2 and the box in us-east-1 at 75 ms round trip on a direct path, with the installed service unit and the local daemon from a release build. A harness stood in for the provider lookups of `kleya remote` and called the same session code. Random and CSV files of 100 MB and 1 GB arrived with matching SHA-256 at 15 to 16 MB/s through the daemon and directly, the same rate as `remote exec cat` on that build. One iperf3 TCP stream on the link carried 45 MB/s. The CLI peaked at 9 MiB resident through the daemon, the daemon at 28 MiB and the service at 34 MiB. Interrupting a 1 GB copy with SIGINT and by restarting the service left nothing under the final name. With `--resume` the next run fetched only the remaining bytes and the digest matched. The service and the local daemon built from `92474874`, which predates file copy, each ended the session, and the CLI reported it in under half a second with status 74.

Later on 2026-12-16, after the merge of the pipelined protocol and the 64 MiB windows, release builds ran between a c7i.8xlarge in eu-west-2 as controller and an m7i.8xlarge in us-east-1 as box, with the service under its systemd unit, files in tmpfs at both ends and `tests/wire_bench.rs` standing in for the provider lookups. One iperf3 TCP stream carried 330 to 365 Mbit/s. Through the local daemon 1 GiB from the box took a median of 2.9 s uncompressed and 4.5 s compressed for random bytes and 2.7 s and 3.7 s for CSV, against 2.9, 3.9, 2.8 and 4.2 s for `remote exec cat` (five runs each, every digest checked). To the box the same files took medians of 5 to 11 s for copy and 4 to 10 s for piping into `sha256sum`, with single runs between 2.4 and 24 s in both, so that direction of the path set the time and not the command. Directly, without the daemon, every case took 4.9 to 6.5 s including about 2 s of endpoint start. Before the windows the same copy took 67 s. An upload to a full 64 KiB filesystem ended in 0.5 to 0.7 s through the daemon with `no storage space`, having put 0.1 to 0.6 MiB on the wire for a 100 kB file and for 1 GiB of random bytes or CSV, compressed or not. It left nothing on the box and the next command worked. A 4 GiB download with `--resume` that lost its service to a restart kept 351 MB and the next run fetched the remaining 3968 MiB in 10.5 s. One killed with SIGTERM kept 118 MB and was completed in 16 s. Both digests matched. With the command stopped for 15 s in the middle of a download the local daemon held 84 MiB and the service peaked at 108 MiB, which is the stream window. The command itself stayed at 11 MiB through the daemon and reached 86 MiB directly when the box stopped an upload, the window it had filled locally. The throughput figures are from the build that gives the transport a turn between slices. Before it a compressed 1 GiB CSV copy took 8.3 s directly where `remote exec cat` took 6.0 s.

On 2026-12-16 a release build on one c7i.8xlarge (x86_64 Amazon Linux 2023, gp3 volume) was measured over loopback iroh against the service's session loop. Hashing 1 GiB in memory took 0.59 s with SHA-256 and 0.20 s with BLAKE3. A 10 GB partial file was hashed in 37 s from disk and 7.2 s from the page cache with SHA-256 during argument checking, and in 35 s from disk and 2.7 s from cache with BLAKE3 after admission, where the wait from disk is the volume's read rate. An upload of 1 GiB to a destination on a full 64 KiB tmpfs read and sent the whole file in 1.8 to 4.0 s before the change and stopped after 3 MiB in 0.06 to 0.13 s after it, with the reason `no storage space` both times.

A real-time loopback iroh test verified that a silent peer's challenge expired at 60 seconds and the controller binding stayed pending. Run it with `cargo test -p kleya-cli --test service_controller silent_peer_expires -- --ignored`. See the [operator guide](../../../docs/remote-service.md) for setup and recovery.
