# 06 — Launch and Connect

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

This page describes the runtime orchestration that turns `kleya launch`, `kleya connect`, and `kleya terminate` into authenticated `kleya/core/1` + `kleya/node/1` sessions across pluggable compute providers. See [`cli/specs/03-provisioning-and-orchestration.md`](cli/specs/03-provisioning-and-orchestration.md) and [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md) for full cross-capability and plugin RPC flows.

---

## Responsibilities

Legacy SSH launch, `KeyStore` reconciliation, TCP-22 probing, SSH cloud-init waiting, and `execvp ssh` are removed. `kleya launch` invokes the active `kleya-node-<provider>` plugin (`node-provider/v1`) to create a cloud Node, waits for `Running` within `LAUNCH_WAIT_SECONDS_MAX` against the shared `CancellationToken`, enrolls over `kleya/core/1` via local `kleyad`, attaches any requested Space, applies `RemoteMachine`, attaches the Library, runs `RemoteJob`, and opens a `kleya/node/1` interactive shell when `--connect` is passed. `kleya connect` opens a `kleya/node/1` PTY login shell directly via `kleyad`.

---

## Zero-config defaults

Provider-specific compute defaults (`region`, `instance_type`, `disk_gib`, `market`, `ami_alias`) belong to each `kleya-node-<provider>` plugin (`[providers.<name>]`; for `kleya-node-aws`: `eu-west-1`, backend `ec2`, `m8g.xlarge`, `spot` / `one-time`, the Amazon Linux 2023 image for the architecture of the instance type, zero-ingress `kleya-service` SG, encrypted root EBS volume of 100 GiB), while `kleya` enforces shared wait budgets:

| Constant | Value | Purpose |
|---|---|---|
| `LAUNCH_WAIT_SECONDS_MAX` | `600 s` | Maximum wait for `ProviderNodeState == "running"` |
| Readiness budget | `900 s` | Maximum wait after `Running` for `kleya/core/1` enrollment and `kleya-noded` `Ready(true)` |

---

## Launch ↔ connect chaining

`kleya launch` does **not** auto-attach by default.

Validate local inputs (the Library, `RemoteMachine`, `RemoteJob`, `SpaceConfig`, terminal requirement for `--connect`) before spawning provisioning. With `--dry-run`, `kleya-node-<provider>` returns `dry_run_summary` without mutating cloud state or creating bindings. Before that, also with `--dry-run`, `kleya` reads the [backends](nodes/specs/05-compute-provider-plugins.md#backends) of the plugin and lets its enrollment preflight settle backend and enrollment mode. On a real launch, `kleya` generates a 32-byte random `launch_nonce`, invokes `Launch` + `WaitRunning` on `kleya-node-<provider>`, persists the pending `HostBinding`, refuses a reply with another backend than the settled one, starts nothing if SIGINT has come before `Launch`, and reports its progress as described in [Progress of a launch](#progress-of-a-launch).

Machine settings, `--library`, jobs, `--space`, `--wait-bootstrap`, and `--connect` on a Node launch require authenticated Core enrollment over `kleya/core/1` and positive readiness reported by `kleya-noded` over `kleya/node/1`. Reject `--no-wait-bootstrap` with these options. Wait up to 900 seconds after `Running` for Core enrollment and Node readiness, then attach any requested Space via `kleyad`, apply `RemoteMachine`, attach the [Library](#library-of-a-launch), run `RemoteJob`, and open the interactive shell in that order, skipping omitted stages. Stopping on failure or cancellation leaves the Node running and preserves confirmed settings.

`--preset NAME[=VARIABLE]` gives [secrets](11-credentials-and-sso.md#secrets-for-programs) to the job and to the shell. Before the provider is contacted, `kleya` checks that each has a source. Once the provider has settled backend and enrollment, and before anything is started, it checks that each has an [approval](11-credentials-and-sso.md#approval-in-advance), or asks once for all. So nobody is asked about a launch that is refused. A missing secret (`2`) or consent (`10`) therefore launches nothing. If a grant or an approval ends before the Node is ready, nothing is sent, the job or shell and everything after it is left out, and stderr names the commands that go on. The Node keeps running. With `--dry-run`, sources are checked, and nothing is asked or sent. Without a job and a shell, and with `--enrollment fingerprint`, no program would get the secrets, and `--preset` is refused (`2`).

---

## Library of a launch

`--library LIBRARY` attaches a [Library](nodes/specs/06-library.md) to the new Node. Without it, `default_library` of the configuration does, and stderr begins with the reason:

```text
using the Library 'team', which is default_library in /home/me/.config/kleya/config.toml; --no-library leaves it out
```

`--no-library` attaches none. Both options together are refused (`2`).

- **Checked first.** The Library is read, checked and packed before `kleya` asks for `--preset` or contacts the provider, also with `--dry-run`. An invalid or missing one ends the launch with `2`, and nothing is started. For `default_library`, the error also names the file with the setting and `--no-library`, because it can have been set long ago. Settings of `--machine` with which the Node would refuse the Library end the launch in the same way (see [Conflicts](nodes/specs/06-library.md)). The Node gets what was checked, also if the files change while it starts.
- **Launches that do not wait.** `--library` counts as one of the options that `--no-wait-bootstrap` excludes. `--enrollment fingerprint` returns before the Node is paired and attaches none. A launch that attaches none does not read `default_library`, so a mistake in it does not stop the launch, and stderr begins with `this launch does not attach the Library 'team', which is default_library in <file>, because it does not wait for its Node`. A Library that `--library` names is checked.
- **What the servers lack.** A missing command or credential of an MCP server is a warning on stderr and does not change the exit code. For credentials, stderr also names the `kleya library creds sync` command. A launch does not send them itself.
- **A failure.** If the Node refuses the Library, for example because of a conflict, the launch stops like at any failed stage and exits with `2`. If it does not answer or cannot write, that is `74`. The Node stays paired and keeps running. stderr names the items, and then the commands that attach the Library, run the job and open the shell:

  ```text
  the Node keeps running, and nothing after this step was done. To go on, run again:
    kleya library attach team --node dev
    kleya node apply dev job.json
  ```

- **Any other end.** If a launch has started a Node and ends without an attempt to attach the Library, because it does not wait, failed earlier or was interrupted, stderr names every step that is not done, in the order of the launch:

  ```text
  the Node does not have the Library 'team'. Once it is paired and ready, run:
    kleya space attach work --node dev --ws main
    kleya node configure dev machine.json
    kleya library attach team --node dev
  ```

- **Commands to copy.** Each command that a launch names for a step that it left out can be pasted into a shell, whatever names and paths have in them. It has the `--config`, `--profile` and `--region` of the launch, because a Node that is not paired yet is paired with these. Each of the commands does that first, also `kleya space attach`, which signs a grant only for the endpoint that was paired. `--config` is left out for the file that `kleya` finds by itself. This also holds for the commands that go on [without the secrets](#launch--connect-chaining).

---

## Progress of a launch

stderr gets one line for each stage. Times count from the start of the command:

```text
launched: id=i-0123456789abcdef0 name=dev provider=aws scope=<scope>
running: 0 min 21 s; waiting for the Node to connect, for at most 15 min
waiting: 0 min 51 s; the Node is still booting
paired: 1 min 40 s; waiting until the Node is ready
waiting: 1 min 41 s; cloud-init is running: stage 'modules-final'
waiting: 2 min 41 s; cloud-init is running: stage 'modules-final'
```

A `waiting:` line is printed when the reason changes, and otherwise every `LAUNCH_PROGRESS_SECONDS` (60). A reason that had a line within that time gets no other, so reasons that alternate do not fill the screen. If the first attempt of a stage takes that long, the reason is `it has not answered yet`. Before the Node is paired, the reason is the error of the last attempt to reach it. As long as nothing has connected at all, which is normal while a Node starts, the line says `the Node is still booting` instead. If the wait ends without success, the message has the error itself. If a Space, `--machine`, a Library or `--remote-job` follows, a line `attaching space '<space>'`, `applying machine settings`, `attaching the Library '<name>'` or `running the job` says so.

stdout gets the result. `ready:` is printed as soon as the Node is ready, before a Space, machine settings, a Library or a job, whose failure does not make the Node less ready:

| Launch | stdout |
|---|---|
| Waited until the Node was ready | `ready: id=<id> name=<name>`, and at the end `connect with: kleya connect <name>` unless `--connect` is given |
| `--no-wait-bootstrap` | `running: id=<id> name=<name>`, then `connect with: kleya connect <name>` |
| `--enrollment fingerprint` | `running: id=<id> name=<name>`. The hints for the enrollment stay on stderr |

The command after `connect with:` and those on stderr repeat the global options of the caller, as in [Terminal design guidelines](design-guidelines.md#interaction-and-adaptation): for example `kleya --region eu-west-1 connect dev`.

`kleya` stops waiting when the budget is used up, or at once when `Ready` has `is_final`. Both are `CloudInitFailed` (8). The Node keeps running. stderr then shows the reason and what can be done:

```text
the Node is not ready: cloud-init failed in stage 'modules-final': <first error>
see its log with: kleya node exec dev --ignore-readiness -- sudo tail -n 50 /var/log/cloud-init-output.log
end it with: kleya terminate dev --provider aws
```

If the Node was never paired, the first line is `the Node did not connect within 15 min: <last error>`, and the line about the log is left out, because `kleya node exec` cannot reach it either. If a program in the `artifacts` of the provider configuration has an `s3://` URL, a line between them says that the role of the instance profile may not be allowed to read it (`s3:GetObject`), and that the console output of the instance shows the error. The Node cannot say so itself, since `kleyad` is one of these programs. `kleya` does not warn before the launch: only rights that a launch does not need, such as `iam:SimulatePrincipalPolicy`, would tell. The line about the log is also left out for a Node of another version, which `kleya node exec` refuses.

---

## A Node of another version

A launch pairs with `Park` and `allow_revision_mismatch`, because `kleya node update` needs a paired Node. If `kleyad` or `kleya-noded` on the Node has another revision than `kleya`, the launch ends at once with `RevisionMismatch` (74), which names both and `kleya node update`. The Node keeps running. `KLEYA_ALLOW_REVISION_MISMATCH=1` lets the launch go on.

A local `kleyad` of another revision than `kleya` refuses every Node of this release, so a launch that waits fails with `Io` (74) and names `kleya daemon stop` before it launches anything, unless that variable is set.

---

## Commands on a Node that is not ready

Every command that opens a `kleya/node/1` session fails with `CloudInitFailed` (8) and `the Node is not ready: <reason>`, except for [`kleya task`](nodes/specs/07-tasks.md) `list`, `log`, `stop` and `remove`, which start nothing. `kleya node exec` and `kleya connect` accept `--ignore-readiness`, which runs the program or shell all the same. stderr then begins with `the Node is not ready: <reason>`. Pairing and the check of the build revision are still required. The flag also passes over the check that SSH is off, so the line on stderr is the only sign of an open port.

---

## Names of Nodes

**A name belongs to one Node, and nothing moves it.** `kleya launch` refuses a name that is taken with `ConfigInvalid` (2), before it starts a Node and also with `--dry-run`. A name that no Node can have, such as `Dev` or `dev` with a space at its end, is refused before anything else happens. For the others it looks in two places:

1. **This host.** The name is that of any record here, or the ID in one: `pending`, `paired` or `revoked`, of any provider, account and region, or enrolled by hand.
2. **The provider.** `list` for the name shows a Node with exactly that name which has not [ended](#handle-resolution-connect-node-terminate). This covers the account and region of the launch, and so the Nodes of other hosts there, in every backend and not only in the one that launches. If the provider cannot be asked, the launch fails with that error. If only a backend of it cannot be read, the launch goes on, because who may not use that backend would otherwise never get a name, and stderr says `the backend 'box' could not be read, so a Node there can have the name 'dev' too: <reason>`. This look comes before the plugin settles the launch and before `kleyad` is started. With `--preset`, `kleya` looks in both places again after the consent, because nobody knows how long the answer took. A MicroVM has no name at AWS, so only the look on this host finds one. This is left out for a name that `kleya` makes up because `--name` is missing: it is random, and nobody else types it.

```text
the name 'dev' is taken on this host by i-0123456789abcdef0 (aws, 123456789012/eu-west-1). Choose another --name. If that Node is gone, 'kleya terminate dev --provider aws' with the --region and --profile of its launch removes its record
the name 'mac' is taken on this host by a Node that was enrolled by hand. Choose another --name
the name 'dev' is taken at aws by i-0123456789abcdef0 (Running) in 123456789012/eu-west-1. Choose another --name
```

The last message names up to 8 Nodes. It does not suggest to end one, because it can belong to somebody else.

**A launch that fails after the Node was started** keeps the record and the name, because the Node can still run and cost money. This is also so if the Node has ended meanwhile, for example because AWS took a spot instance back. Another launch with the name is refused until `kleya terminate dev` has settled what became of the first one. If the answer of the provider was lost, there is no record, and the second look finds the Node once the provider shows it.

**Two launches at the same moment**, or one with a backend that could not be read, can both find the name free, since a provider such as EC2 lets any number of machines have one name.

- *On two hosts*, both Nodes start with the name. On each of these hosts it means the Node that was launched there, because a name on this host comes first. Any other host gets `4` with both IDs.
- *On one host*, the record that is stored first gets the name. The other launch goes on. stderr says `the name 'dev' was taken on this host while the Node started: it is known here only as i-0fedcba9876543210`, and `ready:`, `running:`, `connect with:` and all hints have the ID in place of the name.

The name on this host is the one that was asked for, whatever name the plugin returns.

**Enrolling by hand.** `kleya node enroll HANDLE --endpoint ID` fails with `ConfigInvalid` (2) if `HANDLE` is already paired with another endpoint: `'mac' is paired with another endpoint on this host. Choose another handle`. A machine that was installed again has a new endpoint and therefore needs a new handle. The command asks no provider, so another host can have launched a Node with the same name. Here the name means the enrolled one. The handle is checked again under the lock with which the record is stored. If another command on this host has taken it meanwhile, for a Node with another endpoint or as the name of a launched one, nothing is stored, and the command fails with `ConfigInvalid` (2). The record of a launched Node is always stored, and without the name if that is taken: stderr then says that it is known only by its ID.

---

## Handle resolution (`connect`, `node`, `terminate`)

- Paired local `HostBinding`s allow `kleya connect` and `kleya node ...` against bare-metal, macOS, and container Nodes with zero cloud provider plugin invocation.
- A handle is the ID of a Node or its exact name, and never a pattern. A name or ID on this host comes first.
- For cloud Nodes, `kleya` queries the active `kleya-node-<provider>` plugin. It asks `describe` for the handle as an ID first. Only if the answer is `not-found`, `config-invalid` or another Node does it ask `list` for the handle as a name. Any other failure ends the command, because a Node whose name looks like that ID would be the wrong one. From the answer to `list` it takes only Nodes with exactly that name that have not ended. A Node has ended if its state is `terminating` or `terminated`, from which none returns:
  - 0 matches → `Error::InstanceNotFound` (3)
  - 1 match → verify `managed == true` (else `Error::UnmanagedInstance` or `Error::UnmanagedNode`, 9), also for a Node found by its ID, and match the local `HostBinding` with that `host_id`. A binding whose name on this host is that ID, or one of another provider, is of another Node
  - >1 matches → `Error::AmbiguousHandle` or `Error::AmbiguousNodeHandle` (4). stderr names up to 8 of them by ID, backend and state, because two backends can each have a Node of that name
  - 0 or 1 matches and a backend in `unread` → `Error::PluginFailed` (70). A backend that was not read can have a Node of that name, so only an ID settles which one is meant

  If every Node with the name has ended, the answer is `InstanceNotFound` (3) as well, or `PluginFailed` (70) with a backend in `unread`, and stderr adds `i-0123456789abcdef0 had this name and has ended`. An ID finds a Node in any state.
- A handle whose `HostBinding` is `revoked` is refused with `ConfigInvalid` (2), before `kleyad` or a plugin is contacted, by every command that needs a paired Node, including `kleya cap --node` and `kleya space --node`. `kleya node revoke`, `kleya terminate` and `kleya space revoke --node` still accept it. `kleya node revoke` also offers to end the Node's access to Spaces (see [Spaces of the Node](cli/specs/01-command-tree.md#spaces-of-the-node)).

---

## Commands on a Node that does not answer

If the Node has not answered after `NODE_WAIT_HINT_SECONDS` (3), the command prints `waiting for Node 'dev' to answer` on stderr. A request that carries a binary gets no such line, because the transfer itself can take minutes, and neither does a wait that says itself what it waits for. If the Node does not answer in time, the command fails with `Io` (74) and:

```text
Node 'dev' did not answer within 30 s. It may be starting, stopped or without a network. 'kleya list --provider aws' shows its state
```

The provider is that of the Node, so the command works without a `default_provider`, and it repeats the global options of the caller. For a Node that was enrolled by hand it is left out, because no provider lists that. The time is the one that the command has waited: `kleyad` dials the Node for up to 15 seconds and then waits 15 seconds for the Node to dial. The command does not wait for longer: only `kleya launch` knows that a Node is about to come up.

---

## Cancellation timeline

```text
SIGINT → main cancels shared CancellationToken
       → active node-provider/v1 plugin receives `cancel` RPC (2s grace, then stdin EOF)
       → kleyad.sock bus wait / readiness poll aborts immediately
       → NodeWaitCancelled / Cancelled → exit 130
```

Cancellation does not roll back provisioning already accepted by the cloud provider. This holds for every step after the Node was started, including the machine settings, the Library, the job and the shell of `--connect`. A Node that has received the whole Library completes the change. The terminal becomes raw only once the shell runs. In raw PTY mode, Ctrl-C transmits to the remote child while external SIGINT cancels the invocation.

---

## Terminate

`kleya terminate <handle> [--provider NAME] [--yes] [--discard-unflushed]` ends a cloud Node in four steps:

1. **Confirm the Node.** A handle without a local `HostBinding` is resolved by the provider, and the binding of the Node that it names is then used. A binding of another provider than the active one is refused with `ConfigInvalid` (2), because an ID is unique only at its own provider. A Node that was enrolled by hand belongs to none. `kleya` then asks `describe` for the Node, also with `--yes`, unless the lookup has just described it. `--expected-account` must be the scope of the record or, without a record, the scope in that description; otherwise the command fails with `ConfigInvalid` (2). Unless `--yes` is given, `kleya` shows the ID and the name at the provider on stderr:

   ```text
   terminate 'dev' (i-0123456789abcdef0)? [y/N]
   terminate 'dev' (i-0123456789abcdef0), given as 'box'? [y/N]
   terminate i-0123456789abcdef0, which has no name? [y/N]
   ```

   What was typed at the terminal before the question does not answer it. For a Node that has ended, the question ends with that, and a name that the provider no longer has is left out:

   ```text
   terminate 'dev' (i-0123456789abcdef0), which has already ended? [y/N]
   terminate i-0123456789abcdef0, given as 'dev', which has already ended? [y/N]
   ```

   Steps 2 and 3 are then left out, because nothing can be unmounted there. Step 4 still runs, so that the plugin can settle what a machine leaves behind, such as a spot request that would start another one. It also runs if this host has a record of the Node from its provider and the provider does not show it as managed any more, because EC2 takes the tags off a terminated instance before it forgets it. If the Node does not exist any more, [A machine that is gone](#a-machine-that-is-gone) says what follows. If it cannot be described for another reason, or is not managed by Kleya and has not ended or has no such record here, nothing is asked and the command fails with that error, also with `--yes`. The binding stays. After the answer the binding is read again, because the Node can have been paired in the meantime. SIGINT at this question declines it (`10`).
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

The command has no `--json` output. stdout has one line, `terminated: id=<id> name=<name>`, with the name on this host, or else the one at the provider, or `-`. After that line, stderr names the [stored secrets](11-credentials-and-sso.md#stored-secrets) that the Node had got, because each works until its issuer ends it. When the Node is not terminated, stderr says `node 'dev' was not terminated`, gives the reason, and names both ways on: repeat the command once the Spaces can unmount, or add `--discard-unflushed`. A Space that confirmed stays unmounted with its leases released, and `kleya space attach` attaches it again. An unconfirmed Space is as its failed unmount left it (see [Teardown and grant expiry](spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry)): still mounted and writable if the mountpoint was busy, or attached but not mounted, with its edits, if the flush failed. A flush that takes longer than the limit goes on after a no, and repeating the command once it has finished finds nothing left to confirm.

## A machine that is gone

A provider forgets a machine some time after its end, EC2 after about an hour. If this host still has a record of it, `kleya terminate` removes the record in place of steps 2 to 4. Without a record, there is nothing to do, and the command exits `3`:

```text
$ kleya terminate dev
i-0123456789abcdef0 does not exist any more in 123456789012/eu-west-1. Remove the record of 'dev' from this host? [y/N] y
gone: id=i-0123456789abcdef0 name=dev
```

`--yes` answers the question. The exit code is `0`, so a script can end a Node without knowing whether the provider was faster. The name is free again afterwards.

The record holds the pairing key, without which this host cannot reach the Node again, and it is often the only trace of a machine in another region. So a machine counts as gone only if all of this holds:

- `describe` for the ID in the record answers `not-found`, with the scope in which the plugin looked.
- That scope is the one in the record.
- The record was last written at least `NODE_RECORD_SETTLE_SECONDS` (600) before `describe` was sent. An answer that takes long says nothing about a record that was written meanwhile.

The record is read again after the question. If another command has changed or removed it, the command exits `3` and changes nothing.

In every other case the record stays, nothing is asked, and stderr says why:

| Situation | What stderr adds | Exit |
|---|---|---|
| The scopes differ: another account, region or profile | `the record of 'dev' is for 123456789012/us-west-1, and the provider looked in 123456789012/eu-west-1: repeat the command with the --region and --profile of the launch` | `3` |
| The plugin does not say where it looked | `the provider did not say in which account it looked, so the record of 'dev' stays. If its plugin is older than this kleya, run: kleya node provider update aws` | `3` |
| The record is too new, or its time is in the future | `the record of 'dev' was written less than 10 min ago, and a provider can take minutes to show a new Node: repeat the command later` | `3` |
| The login has expired, the network is down, or the provider refuses to answer | The error of the provider | As for every command: `70`, or `74` if the plugin gave no answer |
| The Node was enrolled by hand, and the provider does not know it | `'mac' was enrolled by hand, so no provider can end it or say that it is gone. 'kleya node revoke mac' ends the trust of this host in it, which cannot be undone` | `2` or `3` |

A machine that is stopped exists, keeps its record and its name, and can come back. One that has ended cannot. `kleyad` keeps its own copy of the pairing, as it does after every termination.

---

## Assumptions and open questions

**Assumptions**

- Cloud Nodes do not require public DNS or inbound firewall ports; outbound UDP/HTTPS reachability to `iroh` relays and release endpoints suffices.
- A provider that says `not-found` for the ID of a machine that has existed for ten minutes, and names the account and region in which it looked, is right about that place. AWS documents wrong answers of this kind only for a machine that was started moments ago.

**Decisions**

- *Provider lookup authoritative for cloud Nodes, `HostBinding` authoritative for trust.* **Never adopt an unknown Node by name alone.**
- *A taken name is refused.* **No renaming and no option to take a name over.** A script would otherwise go on with a name that it did not choose, or with another Node behind the one that it knows. Another name costs nothing.
- *Look, then launch.* **No lock at the provider.** The gap is a few seconds, and nobody ends the wrong Node through it: a host that has launched a Node keeps to it, and the others are told that there are two. A lock would need a table in the account, with rights and cleaning up of its own.
- *Exact handles.* **`kleya` and the plugin each compare the whole name.** Termination cannot be undone, and either of the two can be of an older version. `kleya` does not trust a plugin to compare names.
- *A failed lookup is no answer.* **Only an answer that the handle is no ID leads to a search by name.** Throttling or a lost connection says nothing about the ID.
- *Names in the lookup of ended Nodes.* **Left out, not sorted last.** A rule such as "the newest wins" would guess. A Node that has ended is no candidate for any command.
- *15-minute readiness budget.* **Allow 900 seconds after `Running` for `cloud-init`, `kleya/core/1` enrollment, and `kleya-noded` readiness.**
- *Unmount Spaces before termination.* **Unmount each Space without force first, and ask if one does not confirm.** A forced unmount would cut off programs that use the mount before the operator has decided. The first attempt also avoids `--takeover` quarantines for a healthy Node.
- *A separate flag for losing edits.* **`--discard-unflushed`, not `--yes`.** `--yes` says that the right Node was named, and scripts pass it by habit. That edits would be lost is known only after the Spaces have answered.
- *Silence means no.* **After 60 seconds the Node is kept.** An unattended terminal must not hold the command for ever, and a Node that runs a little longer can still be terminated, while lost edits cannot be recovered.
- *The provider speaks for a gone machine.* **`kleya terminate` removes the record, and there is no command to forget one by hand.** With such a command an operator, or an agent with `--yes`, could throw away the key of a Node that is only stopped, or in a region that was not asked. Whoever wants a Node gone types `terminate` in any case, and the command asks before it ends one that is still there.
- *What proves that a machine is gone.* **The ID, the place and the age.** Each stands against one way in which `not-found` can be wrong: a name that somebody has reused, another account or region, and a provider that does not show a new machine yet.
- *No cleaning up unasked.* **`kleya list` names records without a Node and removes none.** It asks about one region of one account.
- *A Node that has ended is still terminated.* **`kleya` sends `terminate`, and does not only remove the record.** AWS answers the end of a `persistent` spot instance with another one, which lacks kleya's tags and is in no list. Only the plugin can stop that, and only while EC2 still shows the first instance.
- *The name in the result.* **On stdout, next to the ID.** With `--yes` nobody sees the question, and the line is what remains in a log.
- *A failed bootstrap ends the wait.* **Yes, for `cloud-init` errors only.** The other findings can end by themselves, for example when `kleya-check-ssh` succeeds on the next try.
- *A Library that differs from the machine settings.* **Compared on the operator's machine too.** The rules are the same functions on both sides, and a conflict that is certain must not cost a Node.
- *Provisional results.* **stdout has `ready:` only for a ready Node.** Scripts read it.

**Open questions**

- (None at this stage.)
