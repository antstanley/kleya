# Change: One name, one Node, and an end for the record of a machine that is gone

**Status:** Merged · **Merged:** 2026-12-27 · **Date:** 2026-12-27 · **Owner:** Kleya maintainers · **Target:** Repo-wide (cli, nodes)

`kleya launch` will refuse a name that already belongs to a Node, on this host or at the provider, instead of moving the name to the new one. A Node that has ended will give up its name at once. `kleya terminate` will also finish the job for a machine that is already gone: if the provider says so for the right account and region, it removes the record on this host. In every other case the record stays, and the message says what to do. There is no new command and no new option.

---

## Motivation

A handle is an exact ID or an exact name (`fix/exact-node-names`). Names themselves are still loose. `kleya launch --name dev` twice on one host moves the name to the second Node without a word. `kleya terminate dev --yes` then ends the newer one, and the older one has no name here any more.

The end of a Node is loose too. A spot instance that AWS took back leaves its record on this host, and `kleya terminate` answers `3` and keeps it. `kleya list` and the proposed `kleya status` therefore suggest `kleya node revoke`, which is made for a Node that nobody trusts: it cannot be undone, it tries to reach the Node, and it keeps the record. Also, EC2 lists a terminated instance for about an hour, and for that time its name is ambiguous (`4`) on a host without a record if a new Node has it as well.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`06-launch-and-connect.md`](../../06-launch-and-connect.md) | New section on names; ended Nodes in the lookup; first step, last step and output of `terminate`; decisions |
| [`02-cli-surface.md`](../../02-cli-surface.md) | `launch`, `list` and `terminate` in short |
| [`07-error-model.md`](../../07-error-model.md) | A taken name is `2` |
| [`01-domain-model.md`](../../01-domain-model.md) | A name belongs to one Node on a host; `terminating` in the lifecycle |
| [`08-testing.md`](../../08-testing.md) | Regression coverage |
| [`cli/specs/03-provisioning-and-orchestration.md`](../../cli/specs/03-provisioning-and-orchestration.md) | When `terminate` removes the record |
| [`nodes/specs/05-compute-provider-plugins.md`](../../nodes/specs/05-compute-provider-plugins.md) | State `terminating`; `scope` in a `not-found` answer; `launch` needs the account; `terminate` for an instance that has ended |
| [`nodes/specs/canonical-types.schema.json`](../../nodes/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/cli-reference.md`](../../../docs/cli-reference.md) (`launch`, `list`, `terminate` with its output and exit codes, `node enroll`), [`docs/nodes.md`](../../../docs/nodes.md) (names, the end of a Node, the wire contract for plugins), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) ("A handle finds no Node", which says today that the record of a gone machine stays, and an entry for a taken name) and [`skills/using-kleya/SKILL.md`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

"Current text" is that of `main` once `fix/exact-node-names` is merged. Links in quoted text resolve from this file and are adjusted at the merge.

### `.specs/06-launch-and-connect.md` → Names of Nodes (Add)

A new section before "Handle resolution":

> ## Names of Nodes
>
> **A name belongs to one Node, and nothing moves it.** `kleya launch` refuses a name that is taken with `ConfigInvalid` (2), before it starts a Node and also with `--dry-run`. A name that no Node can have, such as `Dev` or `dev` with a space at its end, is refused before anything else happens. For the others it looks in two places:
>
> 1. **This host.** The name is that of any record here, or the ID in one: `pending`, `paired` or `revoked`, of any provider, account and region, or enrolled by hand.
> 2. **The provider.** `list` for the name shows a Node with exactly that name which has not [ended](../../06-launch-and-connect.md#handle-resolution-connect-node-terminate). This covers the account and region of the launch, and so the Nodes of other hosts there. If the provider cannot be asked, the launch fails with that error. This is left out for a name that `kleya` makes up because `--name` is missing: it is random, and nobody else types it.
>
> ```text
> the name 'dev' is taken on this host by i-0123456789abcdef0 (aws, 123456789012/eu-west-1). Choose another --name. If that Node is gone, 'kleya terminate dev' removes its record
> the name 'mac' is taken on this host by a Node that was enrolled by hand. Choose another --name
> the name 'dev' is taken at aws by i-0123456789abcdef0 (Running) in 123456789012/eu-west-1. Choose another --name
> ```
>
> The last message names up to 8 Nodes. It does not suggest to end one, because it can belong to somebody else.
>
> **A launch that fails after the Node was started** keeps the record and the name, because the Node can still run and cost money. This is also so if the Node has ended meanwhile, for example because AWS took a spot instance back. Another launch with the name is refused until `kleya terminate dev` has settled what became of the first one. If the answer of the provider was lost, there is no record, and the second look finds the Node once the provider shows it.
>
> **Two launches at the same moment** can both find the name free, since a provider such as EC2 lets any number of machines have one name.
>
> - *On two hosts*, both Nodes start with the name. On each of these hosts it means the Node that was launched there, because a name on this host comes first. Any other host gets `4` with both IDs.
> - *On one host*, the record that is stored first gets the name. The other launch goes on. stderr says `the name 'dev' was taken on this host while the Node started: it is known here only as i-0fedcba9876543210`, and `ready:`, `running:`, `connect with:` and all hints have the ID in place of the name.
>
> The name on this host is the one that was asked for, whatever name the plugin returns.
>
> **Enrolling by hand.** `kleya node enroll HANDLE --endpoint ID` fails with `ConfigInvalid` (2) if `HANDLE` is already paired with another endpoint: `'mac' is paired with another endpoint on this host. Choose another handle`. A machine that was installed again has a new endpoint and therefore needs a new handle. The command asks no provider, so another host can have launched a Node with the same name. Here the name means the enrolled one. The handle is checked again under the lock with which the record is stored. If another command on this host has taken it meanwhile, for a Node with another endpoint or as the name of a launched one, nothing is stored, and the command fails with `ConfigInvalid` (2). The record of a launched Node is always stored, and without the name if that is taken: stderr then says that it is known only by its ID. The handle is checked again under the lock with which the record is stored. If another command on this host has taken it meanwhile, for a Node with another endpoint or as the name of a launched one, nothing is stored, and the command fails with `ConfigInvalid` (2). The record of a launched Node is always stored, and without the name if that is taken: stderr then says that it is known only as its ID.

### `.specs/06-launch-and-connect.md` → Handle resolution (`connect`, `node`, `terminate`) (Modify)

Current text:

> From the answer to `list` it takes only Nodes with exactly that name:

Becomes:

> From the answer to `list` it takes only Nodes with exactly that name that have not ended. A Node has ended if its state is `terminating` or `terminated`, from which none returns:

Current text:

> stderr names up to 8 of them by ID and state, because the provider can still list a terminated Node beside a new one of the same name

Becomes:

> stderr names up to 8 of them by ID and state

Add after the list of matches:

> If every Node with the name has ended, the answer is `InstanceNotFound` (3) as well, and stderr adds `i-0123456789abcdef0 had this name and has ended`. An ID finds a Node in any state.

### `.specs/06-launch-and-connect.md` → Terminate (Modify)

Current text:

> A Node that was enrolled by hand belongs to none. Unless `--yes` is given, `kleya` then asks `describe` for the Node and shows its ID and its name at the provider on stderr:

Becomes:

> A Node that was enrolled by hand belongs to none. `kleya` then asks `describe` for the Node, also with `--yes`, unless the lookup has just described it. `--expected-account` must be the scope of the record or, without a record, the scope in that description; otherwise the command fails with `ConfigInvalid` (2). Unless `--yes` is given, `kleya` shows the ID and the name at the provider on stderr:

Current text:

> If the Node cannot be described, for example because it is gone, or is not managed by Kleya, nothing is asked and the command fails with that error. The binding stays. With `--yes` the provider is told to end the Node of the binding all the same, and if it confirms that, the binding goes. After the answer

Becomes:

> For a Node that has ended, the question ends with that, and a name that the provider no longer has is left out:
>
> ```text
> terminate 'dev' (i-0123456789abcdef0), which has already ended? [y/N]
> terminate i-0123456789abcdef0, given as 'dev', which has already ended? [y/N]
> ```
>
> Steps 2 and 3 are then left out, because nothing can be unmounted there. Step 4 still runs, so that the plugin can settle what a machine leaves behind, such as a spot request that would start another one. It also runs if this host has a record of the Node from its provider and the provider does not show it as managed any more, because EC2 takes the tags off a terminated instance before it forgets it. If the Node does not exist any more, [A machine that is gone](#a-machine-that-is-gone) says what follows. If it cannot be described for another reason, or is not managed by Kleya and has not ended or has no such record here, nothing is asked and the command fails with that error, also with `--yes`. The binding stays. After the answer

Current text:

> The command has no `--json` output; stdout carries only `terminated <id>`.

Becomes:

> The command has no `--json` output. stdout has one line, `terminated: id=<id> name=<name>`, with the name on this host, or else the one at the provider, or `-`.

### `.specs/06-launch-and-connect.md` → A machine that is gone (Add)

A new section after "Terminate":

> ## A machine that is gone
>
> A provider forgets a machine some time after its end, EC2 after about an hour. If this host still has a record of it, `kleya terminate` removes the record in place of steps 2 to 4. Without a record, there is nothing to do, and the command exits `3`:
>
> ```text
> $ kleya terminate dev
> i-0123456789abcdef0 does not exist any more in 123456789012/eu-west-1. Remove the record of 'dev' from this host? [y/N] y
> gone: id=i-0123456789abcdef0 name=dev
> ```
>
> `--yes` answers the question. The exit code is `0`, so a script can end a Node without knowing whether the provider was faster. The name is free again afterwards.
>
> The record holds the pairing key, without which this host cannot reach the Node again, and it is often the only trace of a machine in another region. So a machine counts as gone only if all of this holds:
>
> - `describe` for the ID in the record answers `not-found`, with the scope in which the plugin looked.
> - That scope is the one in the record.
> - The record was last written at least `NODE_RECORD_SETTLE_SECONDS` (600) before `describe` was sent. An answer that takes long says nothing about a record that was written meanwhile.
>
> The record is read again after the question. If another command has changed or removed it, the command exits `3` and changes nothing.
>
> In every other case the record stays, nothing is asked, and stderr says why:
>
> | Situation | What stderr adds | Exit |
> |---|---|---|
> | The scopes differ: another account, region or profile | `the record of 'dev' is for 123456789012/us-west-1, and the provider looked in 123456789012/eu-west-1: repeat the command with the --region and --profile of the launch` | `3` |
> | The plugin does not say where it looked | `the provider did not say in which account it looked, so the record of 'dev' stays. If its plugin is older than this kleya, run: kleya node provider update aws` | `3` |
> | The record is too new, or its time is in the future | `the record of 'dev' was written less than 10 min ago, and a provider can take minutes to show a new Node: repeat the command later` | `3` |
> | The login has expired, the network is down, or the provider refuses to answer | The error of the provider | As for every command: `70`, or `74` if the plugin gave no answer |
> | The Node was enrolled by hand, and the provider does not know it | `'mac' was enrolled by hand, so no provider can end it or say that it is gone. 'kleya node revoke mac' ends the trust of this host in it, which cannot be undone` | `2` or `3` |
>
> A machine that is stopped exists, keeps its record and its name, and can come back. One that has ended cannot. `kleyad` keeps its own copy of the pairing, as it does after every termination.

### `.specs/06-launch-and-connect.md` → Assumptions and open questions (Add)

Under Assumptions:

> - A provider that says `not-found` for the ID of a machine that has existed for ten minutes, and names the account and region in which it looked, is right about that place. AWS documents wrong answers of this kind only for a machine that was started moments ago.

Under Decisions:

> - *A taken name is refused.* **No renaming and no option to take a name over.** A script would otherwise go on with a name that it did not choose, or with another Node behind the one that it knows. Another name costs nothing.
> - *Look, then launch.* **No lock at the provider.** The gap is a few seconds, and nobody ends the wrong Node through it: a host that has launched a Node keeps to it, and the others are told that there are two. A lock would need a table in the account, with rights and cleaning up of its own.
> - *The provider speaks for a gone machine.* **`kleya terminate` removes the record, and there is no command to forget one by hand.** With such a command an operator, or an agent with `--yes`, could throw away the key of a Node that is only stopped, or in a region that was not asked. Whoever wants a Node gone types `terminate` in any case, and the command asks before it ends one that is still there.
> - *What proves that a machine is gone.* **The ID, the place and the age.** Each stands against one way in which `not-found` can be wrong: a name that somebody has reused, another account or region, and a provider that does not show a new machine yet.
> - *No cleaning up unasked.* **`kleya list` names records without a Node and removes none.** It asks about one region of one account.
> - *A Node that has ended is still terminated.* **`kleya` sends `terminate`, and does not only remove the record.** AWS answers the end of a `persistent` spot instance with another one, which lacks kleya's tags and is in no list. Only the plugin can stop that, and only while EC2 still shows the first instance.
> - *The name in the result.* **On stdout, next to the ID.** With `--yes` nobody sees the question, and the line is what remains in a log.

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya connect`, `kleya terminate` (Modify)

Add to the bullets:

> - `kleya launch` refuses a `--name` that a Node on this host or at the provider already has, with `ConfigInvalid` (2) and before it starts a Node. See [Names of Nodes](../../06-launch-and-connect.md).

Current text:

> 'kleya node revoke NAME' forgets one that is gone

Becomes:

> 'kleya terminate NAME' with the --region and --profile of its launch removes the record of one that is gone, and asks before it ends one that is not

Current text:

> then invokes `Terminate` on `kleya-node-<provider>` and removes the local `HostBinding` upon authoritative confirmation.

Becomes:

> then invokes `Terminate` on `kleya-node-<provider>` and removes the local `HostBinding` upon authoritative confirmation. If the machine is [gone](../../06-launch-and-connect.md), it only removes the `HostBinding`. stdout has `terminated: id=<id> name=<name>` or `gone: id=<id> name=<name>`.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> Configuration, flag, document, or disabled-capability validation failed

Becomes:

> Configuration, flag, document, or disabled-capability validation failed, or the name for a new Node is taken

### `.specs/01-domain-model.md` → Relationships (Modify)

Current text:

> supplies post-quantum trust state only.

Becomes:

> supplies post-quantum trust state only. On one host, a name belongs to at most one `HostBinding` and never moves to another while that exists (see [Names of Nodes](../../06-launch-and-connect.md)).

### `.specs/01-domain-model.md` → Lifecycle: cloud Node (Modify)

Current text:

> ```text
>    pending ── Launch ──▶ running ── Terminate ──▶ stopping ──▶ terminated
> ```

Becomes:

> ```text
>    pending ── Launch ──▶ running ── Terminate ──▶ terminating ──▶ terminated
> ```

### `.specs/08-testing.md` → Regression coverage (Add)

> - Exercise names with a fake plugin (`handles`): a launch with a name that a record of each state, a record of another provider, an enrolled Node or a Node at the provider has must send no `launch`, also with `--dry-run`; one that only ended Nodes have, or that `kleya` made up, must send it. Save two records with one name at the same time, and check that one of them has it and that the other launch goes on with its ID. Pair a Node with a handle that another one gets while `kleyad` answers, and check that the record of the first is unchanged. Check each condition and each row for a [machine that is gone](../../06-launch-and-connect.md), with and without `--yes`, and that the record is unchanged, byte by byte, wherever it stays.
> - Exercise `terminate` of `kleya-node-aws` for an instance that has ended, with and without its tags (`ec2_requests`): an open spot request of kleya is cancelled, a replacement is named, and no `TerminateInstances` is sent. A launch for which STS names no account sends no `RunInstances`.

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> removes `HostBinding` upon authoritative termination confirmation,

Becomes:

> removes `HostBinding` upon authoritative termination confirmation, or without `Terminate` if the machine is [gone](../../06-launch-and-connect.md),

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Wire protocol (`node-provider/v1`) (Modify)

Current text:

> After any other error it does not. An answer about another Node to `wait-running` is `Io` (74).

Becomes:

> After any other error it does not. An answer about another Node to `wait-running` is `Io` (74).
>
> **The end of a Node.** `terminating` and `terminated` mean that a machine will never run again, and `kleya` gives its name to the next one. A machine that is only being stopped is `stopping`. A `not-found` answer to `describe` can carry `scope`, in the form that `ProviderNode` has. It says that this account and region were asked, that they were verified, and that no machine there has this ID. `kleya` may then [remove the record](../../06-launch-and-connect.md) of the Node with its key. A plugin that is not sure leaves `scope` out. `kleya` ignores it with any other code or request, and in an answer with `id` 0. An ID names one machine in all scopes of a provider and is never used again; where the provider's own IDs do not have this property, the plugin puts the place into the ID. `terminate` for a Node that has ended settles what it leaves behind and answers `ok`, also if the Node is not shown as managed any more.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Reference AWS provider (`kleya-node-aws`) (Modify)

Current text:

> so that a Node that has one all the same is known only by its ID.

Becomes:

> so that a Node that has one all the same is known only by its ID. `not-found` has a `scope` only if EC2 answered `InvalidInstanceID.NotFound` and STS has named the account. It has none if EC2 or STS is asked at another endpoint than that of AWS, which the configuration, the environment or the profile can name for one of them alone: an emulator knows no instance of the account whose ID it repeats. EC2's `shutting-down` is `terminating`.

Current text:

> Each failure can be repeated.

Becomes:

> Each failure can be repeated. For an instance that has already ended, `terminate` does all this for the spot request, whether or not the instance still has kleya's tags, and does not call `TerminateInstances`.

Current text:

> - **Unclear launches:** If

Becomes:

> - **Account:** `launch` fails with `provider` before it starts anything if STS does not name the account, also with `--dry-run`. The record on the operator's machine would otherwise not say where the Node is.
> - **Unclear launches:** If

---

## Type changes

[`nodes/specs/canonical-types.schema.json`](../../nodes/specs/canonical-types.schema.json): one more state, and an optional field in the `error` variant of `NodeProviderResponse`, which is shown alone. `HostBinding` does not change.

```json
{
  "$comment": "Changed: ProviderNodeState gains terminating. The error variant of NodeProviderResponse gains scope.",
  "$defs": {
    "ProviderNodeState": {
      "type": "string",
      "enum": ["pending", "running", "stopping", "stopped", "terminating", "terminated", "unknown"]
    },
    "NodeProviderResponse": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["id", "kind", "code", "message"],
          "properties": {
            "id": { "type": "integer", "minimum": 1 },
            "kind": { "const": "error" },
            "code": { "enum": ["config-invalid", "not-found", "timeout", "unmanaged", "provider", "cancelled", "capacity", "quota", "conflict"] },
            "message": { "type": "string", "minLength": 1 },
            "scope": { "type": "string", "minLength": 1, "description": "Only with not-found for describe: the verified scope in which no machine has the ID." }
          }
        }
      ]
    }
  }
}
```

---

## Implementation notes

### Pull requests

Each is useful alone. The third comes last, because a refused name needs a way to free it.

1. **An ended Node gives up its name.**
   - `ProviderNodeState::Terminating` in [`node-core/src/provider.rs`](../../../crates/node-core/src/provider.rs), with a method that says whether a state is an end.
   - [`kleya-node-aws/src/mapping.rs`](../../../crates/kleya-node-aws/src/mapping.rs) maps `ShuttingDown` to it, and `wait_running` in [`ec2.rs`](../../../crates/kleya-node-aws/src/ec2.rs) gives up on it as on `Terminated`.
   - `only_named` in [`kleya-cli/src/node.rs`](../../../crates/kleya-cli/src/node.rs) leaves ended Nodes out.
2. **`kleya terminate` finishes what is gone.**
   - `resolve_provider_node_id` returns the whole `ProviderNode`, so a Node without a record needs no second `describe`, and [`terminate.rs`](../../../crates/kleya-cli/src/terminate.rs) checks its scope against `--expected-account`. With a record, `describe` is called also with `--yes`.
   - `NodeProviderClient::describe` tells `not-found` with its scope from an error. In `kleya-node-aws`, `build_ec2` keeps whether STS named the account, because its `scope` falls back to the region.
   - Whether the Node has ended is checked before whether it is managed, if there is a record. `terminate` in `ec2.rs` does the same, with `has_ended` of [`spot.rs`](../../../crates/kleya-node-aws/src/spot.rs), and then leaves out `TerminateInstances`, which a policy that asks for the tag would refuse.
   - `launch` in [`rpc.rs`](../../../crates/kleya-node-aws/src/rpc.rs) fails if `build_ec2` has no account.
   - The age is the time since the last modification of the record's file. `NODE_RECORD_SETTLE_SECONDS` goes into `limits.rs` of `kleya-core`.
   - The record is read again after the question, and removed only if nothing in it has changed and it is still old enough, all under one lock of the store. A Node that was paired meanwhile has a new time.
   - The output line, and the hint in [`missing_nodes.rs`](../../../crates/kleya-cli/src/missing_nodes.rs).
3. **A taken name is refused.**
   - `node_names.rs` looks at both places. `run_launch` calls it before `enrollment_preflight`, and with `--dry-run`. The look at this host comes before `launch_controller`, which can start `kleyad`. The provider is asked only if `--name` is given.
   - `BindingStore::save` in [`bindings.rs`](../../../crates/kleya-cli/src/bindings.rs) checks under its lock whether the name is an ID or a name of another record. If so, it stores the record without the name and says so to its caller. A name whose record does not exist is free. `run_launch` passes the name that was asked for, and not that of the reply as now, and then uses the ID as the handle, also for `pair_and_wait`, which saves the name a second time.
   - `run_node_enroll` compares `--endpoint` with that of a paired record. It ignores the option there now, and reports the Node of the record as enrolled.

### Tests

- Limits: a record that is 599, 600 and 601 seconds old, and one with a time in the future.
- `not-found` with the right scope, another scope, a record with only a region, and none; from EC2 with STS answering and refusing, in `ec2_requests`; `InvalidInstanceID.Malformed` has no scope.
- A Node that has ended: no Space is asked, `terminate` is still sent, with a record also if it is not managed any more; without a record that is `9`. A stopped Node keeps its record and its name.
- SIGINT during `describe` and at the question: `10`, and the record stays.
- `--expected-account` without a record: another scope is `2` and sends no `terminate`.
- Two processes that save one name at the same time. The checks use files and a fake plugin, so they also run on macOS, where a store that ignores case must not take `Dev` for `dev`.

### Records and binaries of earlier versions

`HostBinding` and the file of names keep their form. A record that lost its name to a later launch stays, and is known by its ID. Its Node may still run: `kleya list` shows both Nodes with the name. A record whose scope has no account, from a launch for which STS gave no answer, never matches, so it stays until EC2 shows the instance as ended or the operator ends it.

`kleya` and its plugin refuse a state or field that they do not know, so a plugin with this change needs a `kleya` with it (`74` otherwise). `kleya update` replaces both.

### What others can do

- **A hostile or slow Node** has no part in this. No answer of a Node is used, and none is waited for.
- **Somebody else in the account** can give a machine the name `dev` and the tags of kleya. A launch with that name is then refused, and hosts without a record get `4` or that machine. A host with a record keeps to its own Node.
- **A slow provider.** A launch makes one more call to it. As for the other calls, Ctrl-C ends the wait, within the 2 seconds that a plugin gets.

### Macs, containers and other providers

The record and the rules for names are the same on Linux and macOS, and nothing here runs on a Node, so it does not matter whether systemd is there. A Mac or container that was enrolled by hand keeps its name for as long as its record exists.

### Proposals that touch the same text

- [`node_health`](../2026-12-26-node_health.md): `kleya status` suggests `kleya node revoke` for a Node that does not answer. Whichever is merged second changes that line. For a Node with a provider it becomes `'kleya terminate dev-3' with the --region and --profile of its launch removes the record if it is gone, and asks before it ends one that is not`. For an enrolled one, `kleya node revoke` stays.
- [`aws_compute_backends`](../2026-12-26-aws_compute_backends.md): its table of states gets a row `terminating`, with `shutting-down` for EC2, `DEACTIVATING`, `STOPPING` and `DEPROVISIONING` for Fargate and `TERMINATING` for MicroVMs. These leave the row `stopping`. For each backend it says which answer of AWS proves that a machine is gone; a missing cluster or a backend in `unread` proves nothing. A MicroVM has no name at AWS, so only the check on this host finds it. A backend in `unread` does not stop a launch.
- [`node_agent_jobs`](../2026-12-26-node_agent_jobs.md): `kleya terminate` asks a Node for its tasks before the question. It leaves this out for a Node that has ended or is gone.
- [`aws_resource_setup`](../2026-12-26-aws_resource_setup.md): `teardown` refuses while a Node is not `terminated`. `terminating` counts as not terminated there, as `shutting-down` does now.
- [`launch_progress`](../2026-12-26-launch_progress.md) is built. This change replaces the end of its line for `kleya list`.

### References

- [Eventual consistency in the Amazon EC2 API](https://docs.aws.amazon.com/ec2/latest/devguide/eventual-consistency.html): right after `RunInstances`, `InvalidInstanceID.NotFound` "does not mean the instance does not exist". AWS advises to ask again for up to "a few minutes".
- [`DescribeInstances`](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DescribeInstances.html): a terminated instance stays in the answer for "usually less than one hour". While an Availability Zone is disrupted, a call for its instances or without IDs fails, and does not answer that they do not exist.
- [Amazon EC2 instance state changes](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-instance-lifecycle.html): a terminated instance cannot be recovered, and its tags are gradually removed while it is still shown.

---

## Merge plan

1. Merge after `fix/exact-node-names`, whose text the blocks above quote.
2. Apply each Proposed changes block to its page, adjust its links, point links to a new section at its anchor, and set the page's `**Date:**`.
3. Fold the state and the field into `nodes/specs/canonical-types.schema.json`, keeping the other variants of `NodeProviderResponse`.
4. Bring the user documentation and the skill up to date with the pull request that changes the behaviour. The skill gets three rules: choose another name if one is taken, never end a Node to free its name without asking, and never run `kleya terminate --yes` to find out whether a Node is gone.
5. Set `**Status:**` to `Merged`, add `**Merged:**`, move this file to `.specs/changes/merged/`, add one `../` to its relative links, and move its entry in `.specs/README.md`.

---

## Assumptions and open questions

**Assumptions**

- The persistent spot request of an instance that ended without `kleya terminate`, and that EC2 has forgotten, cannot be found through the instance any more. If it started a replacement, that runs on without kleya's tags, as it does today. `spot_type = "persistent"` is not the default, and `docs/nodes.md` says so.
- The clock of the operator's machine is not wrong by ten minutes between a launch and the end of the same Node.

**Decisions**

- *No command for enrolled Nodes that are gone.* **`kleya node revoke` is right for them.** Nobody can say whether a Mac is gone or only switched off, and its disk still holds a key that this host would trust. Its handle cannot be enrolled again in any case, because its nonce is derived from the handle. What is left is one small file and a name.
- *Names in the lookup of ended Nodes.* **Left out, not sorted last.** A rule such as "the newest wins" would guess. A Node that has ended is no candidate for any command.
- *A state of its own.* **`terminating`.** EC2's `shutting-down` is reported as `stopping` now, like a Node that will come back. Without the difference, `kleya launch --name dev` right after `kleya terminate dev` would be refused for minutes.
- *No second look after a launch.* **Two hosts with the same name are not told.** Each of them works with its own Node, `kleya list` shows both, and a third host gets `4`.
- *No `--json` for `terminate`.* **The line and the exit code are enough.** A script needs the ID, the name and which of the two things happened.

**Open questions**

- *A record whose account can never be asked again*, because it was closed or the operator has lost access. `kleya terminate` keeps it. Should there be a way to remove it? **Recommendation:** no. If it is paired, `kleya node revoke` takes it out of `kleya list` and `kleya status`; one that was never paired is in neither. Only its name stays taken. A way around the proof would be used in the wrong region sooner than for a closed account.
- *The copy of the pairing in `kleyad`.* It stays after every termination today, one small file for each Node, and is read at each start of `kleyad`. Should `terminate` remove it as well? **Recommendation:** not here. It harms nobody, it is a last resort if a record was removed wrongly, and removing it needs a new request on the bus.
