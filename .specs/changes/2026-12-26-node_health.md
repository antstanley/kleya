# Change: See the state of all Nodes at once

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** cli, with additions to nodes, core and spaces

`kleya status` asks this host and every paired Node at the same time and prints what needs attention first: a disk or memory that is nearly full, access to a Space that ends soon, edits that are not stored, a Node that does not answer or runs another build. Below that comes one line for each host and one for each Space on it. The exit code tells a script whether all is well, something needs attention, or a Node could not be asked. A Node that is slow or gone does not hold up the others, because `kleyad` serves requests to different Nodes at the same time. Pull requests 1 and 2 are done, and `kleya status` is on `main`. It shows disk, memory and load of the operator's own machine only. What a Node says about its own, and when its synced credentials end, is still to come.

---

## Motivation

With three Nodes and five agents, these things were found out by chance or too late:

- One Node had used 96 % of its disk, just before builds would have failed.
- Memory ran out twice.
- The synced login of the agents on a Node ends after 24 hours by default. A script renews it every ten hours, and nothing shows when it was forgotten.
- Access to a Space ends at a fixed time, 24 hours after it was given unless another time was chosen. What a program writes after that is not stored. No overview says when that is, neither for a Node nor for the operator's own machine.

`kleya list` cannot say any of this. It asks the provider which instances run and knows nothing of what is inside. It names paired Nodes of that provider that the answer lacks, but not those of another provider or without one. The rest takes shell commands on each Node, one Node after another.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | A row and a new section with the whole command |
| [`02-cli-surface.md`](../02-cli-surface.md) | The command, its JSON, SIGINT |
| [`07-error-model.md`](../07-error-model.md) | Exit codes of the command |
| [`core/specs/02-transport-and-alpn-router.md`](../core/specs/02-transport-and-alpn-router.md) | Requests to different Nodes do not wait for each other; how many handshakes run at once |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | What `health` measures |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Two more facts in `Status` |
| [`08-testing.md`](../08-testing.md), [`architecture-principles.md`](../architecture-principles.md) | The tests, and what `node-core` measures and depends on |
| The global [`canonical-types.schema.json`](../canonical-types.schema.json), and those of [`cli`](../cli/specs/canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json) and [`spaces`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/nodes.md`](../../docs/nodes.md) (a section "See how all Nodes are"), [`docs/spaces.md`](../../docs/spaces.md) (under "When the grant expires"), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (run `kleya status` before starting long work, and on a Node to see its own disk).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

> | **Status** | `kleya status [HANDLE...] [--json]` | No | Local `kleyad` if a Node is paired + remote `kleyad`; `kleya-noded` and `kleya-spaced` for their parts |

### `.specs/cli/specs/01-command-tree.md` → Status of all hosts (Add)

A new section before "Node revocation". Done with pull request 2, except for what a Node says about its disk, memory, load, work and readiness (pull requests 3 and 5) and for `credentials-end` and the volume of a local store (pull request 4):

> ## Status of all hosts
>
> `kleya status [HANDLE...] [--json]` shows how this host and the Nodes that it has paired are now. It needs no provider and no cloud credentials. Without a `HANDLE` it covers this host and every `paired` binding, with one only the Nodes named. A `pending` or `revoked` binding is left out. On a Node, which has paired nobody, it shows that Node itself. It changes nothing.
>
> ```text
> $ kleya status
> problem	this-host	disk of /home/me: 3.9 GiB of 100 GiB free. Delete what is not needed, for example the output of old builds
> problem	dev	space 'work': access ends in 1h 40m. Before that, run kleya space attach work --node dev with the --ws or --shared-write that it should have
> unknown	dev-3	did not answer within 15 s. It may be starting, stopped or gone. 'kleya list --provider aws' shows its state. Only if it is gone for good, forget it with 'kleya node revoke dev-3', which cannot be undone
> host	this-host	problem	disk 97%	memory 48%	load 2.1/10	-
> host	dev	problem	disk 61%	memory 71%	load 14.2/16	3 sessions, 2 tasks
> host	dev-2	ok	disk 22%	memory 12%	load 0.1/8	idle
> host	dev-3	unknown	-	-	-	-
> space	this-host	work	9h 5m left	main clean
> space	dev	work	1h 40m left	api pending 3 files, web clean
> $ echo $?
> 1
> ```
>
> The first word of a line says what it is. All `problem` lines come first, then all `unknown` lines, then the hosts, then the Spaces. If there is nothing to report, the output begins with the hosts. Hosts are in the order of their names, with this host first. Columns are separated by single tabs, and `-` stands for something that is not known or does not apply. The disk column shows the volume with the smallest share free. The last column has the running work of a Node, and is `-` for this host.
>
> The fourth column of a `space` line is the time for which the host still has access. It is `ended` if the access has ended and a local store is kept, `stopped` if a store is kept and no daemon runs, and `-` for a daemon without a Space.
>
> **Names.** A machine that is paired under several names is asked once, under the first name that it accepts, and has one line. `other_names` in `--json` has the others. An alias is only shown if a printed command can use it. The host ID stands for one that is `this-host`, the word for this host, for one that begins with `-`, and for one that is also the host ID of another binding, because every command would take it for that one.
>
> ### What is a problem
>
> | `kind` | Condition |
> |---|---|
> | `disk` | Of a volume, also that of the local store of a Space, less than `STATUS_DISK_FREE_PERCENT_MIN` (10) percent and less than `STATUS_DISK_FREE_BYTES_MIN` (20 GiB) is free |
> | `memory` | On Linux, less than `STATUS_MEMORY_FREE_PERCENT_MIN` (10) percent is free |
> | `access-ends` | The grant of a Space ends in less than `STATUS_END_SECONDS` (7,200), or has ended while the daemon still holds a local store |
> | `credentials-end` | The credentials synced to a Space end in less than `STATUS_END_SECONDS`, and before its grant. Or they have ended, and nobody has synced or revoked any since |
> | `bucket` | A Space with access has heard nothing complete from its bucket for `STATUS_BUCKET_SILENT_SECONDS` (300) or longer, and its daemon names an error |
> | `edits` | A workspace is `failing`, `paused`, `fenced` or `suspended`; the shared data is `failing`; edits are in quarantine that are not restored; a retained store may have edits that are not stored; or `lost_writes` is set |
> | `mount` | A Space with access has a mountpoint and is not mounted, or `stuck_mount` is set |
> | `revision` | `kleyad` or `kleya-noded` is of another build than this `kleya`, so that commands are refused |
> | `not-ready` | The Node refuses programs. The text has its [reason](../nodes/specs/01-protocol-and-readiness.md) |
> | `nodes-stopped` | On a Node, `kleya-noded` is not registered |
>
> The text of each names the command that helps, if there is one. Only a Node that did not answer may be gone, so only then the line names `kleya node revoke`, and says that it cannot be undone. An access that a daemon no longer has may also have been revoked on purpose, and the line says so. For a Space that a Node has without a mount, the command to renew the access has `--no-mount`. `pending` and `flushing` are normal, because every edit is flushed soon. Load is shown and is never a problem: a Node is there to be busy. A `kleya-spaced` of another build is shown in `--json` only, because a mounted Space [keeps the build that it was mounted with](../core/specs/04-supervision-and-updates.md). So is a `kleyad` of another build that `kleya status` finds on the Node that it runs on, because the commands there are not refused.
>
> **A bucket that is silent.** `kleya-spaced` looks at its bucket every `SHARED_POLL_SECONDS` (30), with or without a mount and also if there is nothing to store. `last_applied_at` of the shared data is the time at which it last succeeded, or the begin of the grant if it never did. On a host with a mount that may only contribute, it is [the earlier of two times](../spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping), so that a failure of one half shows. While an expired login or a broken network stops this, `state` stays `clean` until there is something to store. That is why the age of `last_applied_at` decides, and not `state`. Without an error the reason is not known, for example just after a laptop has woken up, and the line is an `unknown` one. A pass that is `publishing` is given its time, but after `STATUS_PUBLISHING_SECONDS_MAX` (3,600) the line is an `unknown` one, because a bucket that takes a request and never answers looks the same.
>
> **A clock that is wrong.** The time left is counted by the clock of this host, which has signed the grants that it gave. A grant or a contact with the bucket that begins more than `RECORD_TIME_SKEW_SECONDS` (300) in the future is an `unknown` line that names the clock, and not a Space that is well.
>
> A fact that a host should have given and did not, such as its disk or the status of one Space, is an `unknown` line of its own. The other facts of that host are shown. A binding that cannot be read is an `unknown` host.
>
> ### Asking
>
> `kleya` asks up to `NODES_ASKED_AT_ONCE` (16) Nodes at the same time, and gives each `NODES_ASKED_SECONDS` (15) for everything. What has arrived by then counts, and the rest is `unknown`. After `NODE_WAIT_HINT_SECONDS` (3), stderr names the Nodes that it still waits for, once. The output is printed when all have answered or their time is over, so that problems can come first. The requests to one Node are, over `kleya/core/1`:
>
> 1. `Park`, admitting another revision. The answer has the revision of `kleyad`. If it is another one, nothing more is asked, because the Node would be refused, and the `problem` line names `kleya node update`.
> 2. `ListCapabilities`, for the revisions and the Spaces with a running daemon.
> 3. `health` to `kleya-noded`.
> 4. `Status` to each Space listed, and to each Space configured on this host. The latter finds a Space whose daemon should run and does not: `kleyad` answers `io` for it and not `not-found`. At most `STATUS_SPACES_MAX` (16) Spaces are asked, those with a daemon first. A line says how many were left out.
>
> This works on a Node that is not ready, starts no program except the readiness command that a Node may be configured with, and does not wait for a session of `kleya/node/1`.
>
> **This host** is measured by `kleya` itself with the same code as on a Node, within `HEALTH_MEASURE_SECONDS` (3): the volumes of the home directory and `/tmp`, the memory and the load (see [`node_core::health`](../../crates/node-core/src/health.rs)). Its Spaces are those that are registered with `kleyad`, have a control socket or have left a local store, at most `STATUS_SPACES_MAX`. If no daemon runs, `kleya` reads `store.json`, as `kleya space status` does. The store is where this host [has recorded it](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store). If that place is missing, for example because its disk is not connected, the Space has an `unknown` line that says what to do. The disk of a store at another place is not measured; pull request 4 brings `store_volume` for that. `kleyad` is asked if it runs, and started only if there is a Node to ask. If it is of another build than `kleya`, the line says `kleya daemon stop`, after which the next command starts the new one, and no Node is asked. A shell on a Node that lacks `KLEYA_RUNTIME_DIR` finds no daemons; an `unknown` line then says how to set it.
>
> ### Exit code
>
> | Result | Exit |
> |---|---|
> | Everything was asked, and there is no problem | `0` |
> | At least one problem, also if something else could not be asked | `1` |
> | No problem was found, but there is at least one `unknown` | `74` |
> | A `HANDLE` is not paired | `3`, or `2` if it is revoked. Nothing is asked |
> | The output cannot be written | `74` |
> | SIGINT. Nothing is printed on stdout, unless printing had begun | `130` |
>
> `--json` emits an `items` envelope with one [`HostStatus`](../cli/specs/canonical-types.schema.json) for each host, also with `1` and `74`. It has the problems, all measured values, every workspace, and times as Unix seconds.
>
> ### What a Node can do
>
> Everything in the answer is a claim of the Node. A Node can hide a full disk or invent one. So nothing in Kleya acts on the answer, and the output is no proof that a Node is safe or that edits are stored: `kleya terminate` still asks each Space to unmount.
>
> - **No command from a claim.** A printed command contains only names that this host has itself, quoted for the shell. A Space that is not configured on this host appears in no command. The grant in `Status` is not checked, because that needs the root key. The line about access therefore never repeats the workspaces or the `--shared-write` that the Node says it has: an operator who copies the command would otherwise give a Node what it asks for.
> - **Marked.** A text from the Node only follows words of `kleya` that say what it is, because agents act on these lines. The text of `stuck_mount`, which ends with a command, is shown for this host only, and whole. For a Node, the line names `kleya space status`.
> - **Bounded.** An answer has at most the size of a frame. One that is too large, not valid or for another Space is `unknown` for that part. Percentages are computed by `kleya`. A text from the Node, such as a reason, is cut after `REMOTE_REASON_CHARS_MAX` (200) characters and [escaped](../design-guidelines.md#text-from-other-hosts). A `space` line names at most `STATUS_WORKSPACES_SHOWN` (8) workspaces and the number of the others.
> - **Its own lines only.** Names of Nodes are those of this host, so a Node cannot speak for another.
>
> **Who may ask.** Only the paired controller of a Node, over `kleya/core/1`, and programs of the same user on the Node. The other hosts of a Space learn nothing from this: disk, memory, load, the number of programs, builds and the names of Nodes are never sent over `kleya/space/1` and never stored in a bucket.

### `.specs/cli/specs/01-command-tree.md` → Assumptions and open questions (Add)

Under Decisions. Done with pull request 2, except for the last one:

> - *A command of its own.* **`kleya status`, not an option of `kleya list`.** `list` asks one provider, needs its login, and its rows are instances. The hosts here are those that are paired, some without a provider, and one is the operator's own machine. An option would change the meaning, the columns, the JSON and the exit codes of `list`.
> - *`1` wins over `74`.* **A known problem is never hidden behind a Node that does not answer.** A script may take `74` for a passing fault and ask again later. A spot Node that is gone would then hide a full disk for as long as nobody forgets it. `1` always means that there is something to read, and the output and `--json` name what could not be asked too.
> - *This host belongs in it.* **Its disk and its own grant end the work too.** The local store of a Space is on it, and the mount of the owner ends after 24 hours like any other.
> - *Two conditions for a disk.* **A share and an amount.** 10 % of 2 TB is plenty, and 20 GiB is more than some Nodes have in all.
> - *Five minutes without the bucket.* **Four polls that each run into their time limit, and some more.** One lost request is no problem, and an expired login is seen long before the grant ends.
> - *Fixed limits.* **No setting.** The exact values are in `--json` for a script with other needs.
> - *Memory of macOS.* **Shown, and never a problem.** macOS compresses memory and swaps before it ends a program, so a low share says little there.
> - *Counts of sessions and tasks.* **No names of programs.** `kleya task list` has those of tasks, and an argument can contain a secret.

### `.specs/02-cli-surface.md` → Subcommands (Add)

Done with pull request 2. A line of the command block, after `kleya list`:

> ```text
> kleya status [HANDLE...] [--json]
> ```

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate` (Add)

Done with pull request 2, which says for now that disk, memory and load are those of this host alone.

> - `kleya status [HANDLE...] [--json]` shows this host and all paired Nodes, with or without a provider: what needs attention, then disk, memory, load, running work, Spaces and when access ends. It exits `0`, `1` for a problem, and `74` if there is none but something could not be asked. See [Status of all hosts](../cli/specs/01-command-tree.md).

### `.specs/02-cli-surface.md` → Output conventions and SIGINT handling (Add)

Done with pull request 2.

> - `kleya status --json` emits `HostStatus` items, also when it exits `1` or `74`.
> - `kleya status` ends within a second after SIGINT with `130`, prints nothing on stdout unless it had begun to, and gives up its requests to all Nodes. It also ends if nobody reads what it prints.

### `.specs/07-error-model.md` → Exit-code mapping (Add)

Done with pull request 2. After the paragraph on updating binaries:

> `kleya status` exits `1` if something needs attention, also if it could not ask everything, and `74` if it found no problem but could not ask a Node or a part of its state. Neither is an error of the command: the result is on stdout in both cases.

### `.specs/core/specs/02-transport-and-alpn-router.md` → Inbound dial fairness and connection parking (Modify)

Done with pull request 1.

Current text:

> A push does not hold the lock that serializes session setup, so requests to other Nodes proceed while it runs.

Becomes:

> **Requests at the same time.** Requests to the same Node wait for each other, except during a push, and requests to different Nodes do not. A Node that does not answer therefore delays nobody else. "The same Node" means the same handle (`provider` and `host_id`) or, if it is known, the same endpoint, because a machine can be paired under two handles. At most `CORE_SETUPS_MAX` (32) requests set up a session at the same time, and further ones wait. A request that finds a parked session needs no place among them. While it waits for a paired Node, a request greets only held connections whose TLS identity is that Node's `node_endpoint`.
>
> *Enrollments.* An enrollment has no pinned endpoint yet, so it greets every held connection and closes those of other Nodes. Therefore only one enrollment runs at a time, as two would close each other's connections, and it leaves out the connections of endpoints for which another request is under way or waits at that moment. Once no request wants such an endpoint any more, the enrollment looks at its connections again. It does not leave out every paired endpoint, because a machine can be enrolled again under another name. An enrollment that names its `target_endpoint` waits for other requests to that endpoint first, and then greets it too.
>
> *Order.* A request waits first for its handle, then for the endpoint, then for the other enrollments if it is one, and last for a place. Nobody who waits for one of these holds a later one, so they cannot block each other for ever. After each wait it looks again whether the Node was revoked, and does not dial it then. No greeting of a held connection begins more than 15 seconds after the first, nor more than 15 seconds after the wait for an incoming dial began, so that a stranger or a Node that sends one silent connection after another cannot keep a request, and those behind it, for ever. A request that is dropped leaves nothing behind. The request of a local client that has left, such as an interrupted `kleya`, ends and gives back its turns and its place, unless it has begun a change (see [Clients that leave](../core/specs/03-capability-bus-ipc.md#clients-that-leave)).

### `.specs/core/specs/02-transport-and-alpn-router.md` → Receive limits before authentication (Modify)

Done with pull request 1.

Current text:

> At most two more are in a `kleya/core/1` handshake: one with this host's controller, and one greeting or revocation notice, because `kleyad` sets up its own sessions one at a time.

Becomes:

> At most `CORE_SETUPS_MAX` + 1 (33) more are in a `kleya/core/1` handshake: one with this host's controller, and one for each request to a Node that sets up a session, including revocation notices. Only local requests take these places. A stranger can occupy no more than the one of an enrollment, because every other request greets its own Node alone.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Modify)

Current text:

> `health` returns the revision.

Becomes:

> `health` returns the revision and the state of the Node, as described in [Health](../nodes/specs/01-protocol-and-readiness.md).

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Health (Add)

A new section after "Control socket":

> ## Health
>
> `kleya-noded` measures when it is asked, and keeps nothing. It takes at most `HEALTH_MEASURE_SECONDS` (3), and a value that it does not have by then, or cannot read, is absent from the answer.
>
> | Value | Linux | macOS |
> |---|---|---|
> | Volumes | `statvfs` of the home directory and `/tmp`, each with the number of its device, so that one volume counts once. Free is what an unprivileged user can still write | The same |
> | Memory | The tightest of these: `MemTotal` and `MemAvailable` of `/proc/meminfo`, and each control group from that of the measuring process upwards that has a `memory.max` | Total and available memory of the system |
> | Load | The first number of `/proc/loadavg`, and the number of processors | The same from the system |
> | Readiness | The result of the [probe](../nodes/specs/01-protocol-and-readiness.md), with its reason | The same |
> | Work | The number of foreground sessions and of running tasks | The same |
>
> - **Memory of a control group.** Used is `memory.current` without `active_file`, `inactive_file` and `slab_reclaimable` of `memory.stat`, because the kernel gives these up before it ends a process. What is in a `tmpfs` counts as used. For `kleya-noded` on a launched Node this finds the limit of `kleya.slice`. `kleya status` that runs in a session there finds that of [its session](../nodes/specs/03-process-io-and-terminals.md). In a container it finds that of the container, where `/proc/meminfo` shows the whole machine.
> - **Readiness.** The probe is that of `Check`. If it takes longer than the limit, the answer has no `readiness`, and `kleya` shows an `unknown` line.
> - **A volume that hangs.** `statvfs` runs on a thread of its own. If one from an earlier request still waits, no further one is started, and the volumes are absent. No path below the mount of a Space is measured. `kleya-spaced` reports the volume of its local store itself.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> `Status` carries that `SpaceGrant` as `grant`, and `--json` has its `role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` without one.

Becomes:

> `Status` carries that `SpaceGrant` as `grant`, and `--json` has its `role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` without one. `Status` also has `credentials_expire_at`, the end of the last synced credentials, and `store_volume`, the size and free space of the volume with the local store. `kleya space status` prints both, and `--json` has them under the same names, or `null`. No value of a credential and no name of a variable is in the answer. When synced credentials end, the daemon wipes them and keeps this time, so that `status` can say that they have ended. `kleya space creds revoke`, a new packet, and the end of the daemon drop it.

---

## Type changes

[`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) gets `HostStatus`. Pull request 2 brings it without `not-ready`, `credentials-end`, `credentials_expire_at` and `store_volume`. An absent field is not known:

```json
{
  "$defs": {
    "HostStatus": {
      "description": "One item of kleya status --json.",
      "type": "object",
      "additionalProperties": false,
      "required": ["host", "is_this_host", "state", "problems", "unknown", "spaces"],
      "properties": {
        "host": { "type": "string", "description": "The handle, or this-host." },
        "host_id": { "type": "string", "description": "Absent for this host." },
        "other_names": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "Further names under which this host has paired the same machine." },
        "is_this_host": { "type": "boolean" },
        "state": { "enum": ["ok", "problem", "unknown"], "description": "problem if there is at least one, or else unknown if anything is unknown." },
        "problems": {
          "type": "array",
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "text"],
            "properties": {
              "kind": { "enum": ["disk", "memory", "access-ends", "credentials-end", "bucket", "edits", "mount", "revision", "not-ready", "nodes-stopped"] },
              "space": { "$ref": "https://kleya.dev/schemas/spaces-canonical-types.schema.json#/$defs/SpaceName" },
              "text": { "type": "string" }
            }
          }
        },
        "unknown": { "type": "array", "items": { "type": "string" }, "description": "What could not be asked, and why." },
        "kleyad_revision": { "type": "string" },
        "health": { "$ref": "https://kleya.dev/schemas/nodes-canonical-types.schema.json#/$defs/NodeHealth" },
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
              "revision": { "type": "string" },
              "running": { "type": "boolean", "description": "Whether its daemon runs." },
              "mounted": { "type": "boolean" },
              "expires_at": { "type": "integer", "minimum": 0 },
              "store_retained": { "type": "boolean", "description": "Whether the host has no access and keeps a local store." },
              "credentials_expire_at": { "type": "integer", "minimum": 0 },
              "store_volume": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/VolumeSpace" },
              "durability": { "$ref": "https://kleya.dev/schemas/spaces-canonical-types.schema.json#/$defs/DurabilityStatus" }
            }
          }
        }
      }
    }
  }
}
```

The global [`canonical-types.schema.json`](../canonical-types.schema.json) gets `VolumeSpace`, because both daemons will send it. Done with pull request 2:

```json
{
  "$defs": {
    "VolumeSpace": {
      "type": "object",
      "additionalProperties": false,
      "required": ["path", "device", "total_bytes", "free_bytes"],
      "properties": {
        "path": { "type": "string", "pattern": "^/", "maxLength": 1024, "description": "The directory that was measured." },
        "device": { "type": "integer", "minimum": 0, "description": "Tells whether two paths are on one volume." },
        "total_bytes": { "type": "integer", "minimum": 1 },
        "free_bytes": { "type": "integer", "minimum": 0, "description": "At most total_bytes, which the code checks." }
      }
    }
  }
}
```

[`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) gets `NodeHealth`. Pull request 2 brings it without `readiness`, `sessions` and `tasks`, because `kleya` measures this host with it. The variant `health` of `NodeControlReply` gets it as the required property `health`:

```json
{
  "$defs": {
    "NodeHealth": {
      "type": "object",
      "additionalProperties": false,
      "required": ["volumes"],
      "properties": {
        "volumes": { "type": "array", "maxItems": 2, "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/VolumeSpace" } },
        "memory": {
          "type": "object",
          "additionalProperties": false,
          "required": ["scope", "limit_bytes", "used_bytes"],
          "properties": {
            "scope": { "enum": ["machine", "group"] },
            "limit_bytes": { "type": "integer", "minimum": 1 },
            "used_bytes": { "type": "integer", "minimum": 0 }
          }
        },
        "processors": { "type": "integer", "minimum": 1, "maximum": 65536 },
        "load": { "type": "number", "minimum": 0 },
        "readiness": {
          "type": "object",
          "additionalProperties": false,
          "required": ["ready"],
          "properties": {
            "ready": { "type": "boolean" },
            "reason": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason" }
          }
        },
        "sessions": { "type": "integer", "minimum": 0 },
        "tasks": { "type": "integer", "minimum": 0 }
      }
    }
  }
}
```

In [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), the variant `status` of `SpaceIpcResponse` gets two optional properties: `credentials_expire_at` (an integer, at least 0) and `store_volume` (a `VolumeSpace`).

---

## Implementation notes

### What was looked at

- **One lock for all Nodes, before pull request 1.** `execute_remote_core_frame` in [`core_session.rs`](../../crates/kleya-daemon/src/core_session.rs) took one lock before it looked for a session and, except for a push, kept it until the answer was there. Without a session it dialed for up to 15 seconds and then waited for up to 15 more. One Node that was switched off therefore held up every request to every other Node for half a minute, not only those of this command.
- **Memory, on Amazon Linux 2023 with kernel 6.18.** While other builds ran, `memory.current` of `kleya-noded.service` was 19.3 GB, of which 16.7 GB were `active_file` and `inactive_file`. Leaving out only `inactive_file`, as some tools do, would have reported 15.2 GB as used, on a machine where 27 of 32 GB were available. The files are readable without privileges.

### Pull requests

1. **One lock for each Node.** Done. Useful alone: `kleya node exec dev` no longer waits because `dev-3` is gone. The one lock has become a map from the binding (`provider`, `host_id`) to a lock that is dropped with its last user, a second such map from the endpoint, and a semaphore with `CORE_SETUPS_MAX` places. A request takes the lock of its handle first, then that of the endpoint if it is known, and then a place, unless it finds a parked session. It gives the place back once the handshake is done, so that a request that waits for its own Node takes none from others. An enrollment also holds one lock for all enrollments, from before the first greeting until its handshake has ended. An endpoint counts as wanted by another request while its lock is in the map. `send_notice` in [`revocation.rs`](../../crates/kleya-daemon/src/revocation.rs) takes the same locks and a place. The order is described in [`turns.rs`](../../crates/kleya-daemon/src/turns.rs). `try_greet_held_dials` has the rule on connections above. Before, a request without a matching connection greeted those of other Nodes and closed them as `unmatched`. The pairing under the lock of `records` stays as it is.
2. **`kleya status`** with everything that exists already: reachable or not, builds, Spaces, end of access, edits, and this host with its disk, memory and load. A Node shows `-` for the rest. The end of access is the main finding, and this part needs nothing new on a Node. Done. It also brings `node_core::health` for this host, and the rule for a bucket that is silent. That was added after an expired login had stopped a Space for an hour, while its `state` was `clean`.
3. **`health`.** Disk, memory, load, readiness and sessions of Nodes. This is the part that operators miss most: the full disk and the lack of memory of the motivation were on Nodes, where `kleya status` shows `-` today. The measuring code is `node_core::health`, a pure function over file contents and one that reads them. `kleya` uses it since pull request 2, and `kleya-noded` will. `unsafe_code` is forbidden, so it uses `rustix` for `statvfs`, and `sysinfo` for memory and load on macOS only.
4. **`credentials_expire_at` and `store_volume`** in `Status`, and the problem `credentials-end`.
5. **Tasks**, once [Let agents on a Node go on without the caller](2026-12-26-node_agent_jobs.md) is there. Pull requests 3 and 4 do not wait for it.

- The constants are in `limits.rs` of `kleya-core`. Compile-time assertions: `HEALTH_MEASURE_SECONDS` is less than `NODES_ASKED_SECONDS`, both percentages are below 100, `NODES_ASKED_AT_ONCE` is not more than the 16 sessions that `kleyad` parks, and it is less than `CORE_SETUPS_MAX`, so that another command finds a place while `kleya status` waits for Nodes that are gone. `space-core` asserts that `STATUS_BUCKET_SILENT_SECONDS` is at least four polls with their time limits.
- `kleya` drops its connection to `kleyad` when the time of a Node is over. `kleyad` then ends the request, because a `ListCapabilities` or `Park` only asks, and a request that has no session yet has changed nothing. A `CapabilityControl` that the Node has already received goes on for up to 60 seconds and delays only requests to the same Node.
- The time left is computed from `expires_at` and the clock of this host, which has signed it.

### Tests

- Each condition at its limit, one below and one above: 9, 10 and 11 percent free with less than 20 GiB; 20 GiB less one byte, exactly, and one byte more with less than 10 percent; 7,199, 7,200 and 7,201 seconds left; 299, 300 and 301 seconds without the bucket. Percentages are compared as products of whole numbers, also for `u64::MAX` bytes.
- 16, 17 and 33 Nodes; 16 and 17 Spaces; 8 and 9 workspaces; a reason of 200 and 201 characters.
- With real loopback `kleyad`s: one Node that does not run, one that accepts and never answers, and one that answers. The command ends within the time of one Node, shows the third one completely, and exits `74`, or `1` if the third one has a problem. Two requests at once to two Nodes, both of which dial in and are held, both succeed. An enrollment at the same time as a request to a paired Node leaves its connection alone. Two enrollments at once both succeed. A machine that is paired under one name is enrolled under another. 31, 32 and 33 requests to Nodes that do not answer: the last one waits, and a revocation notice still ends within its 30 seconds. A revocation during each of them.
- Exit codes: none (`0`), one problem (`1`), one unknown (`74`), both (`1`); `--json` valid in each case and the same with logging on. A closed stdout.
- A fake Node with: free above total, `NaN` and negative load, a path with a line feed, the status of another Space, a grant that claims `--shared-write` (no such text is printed), a frame that is too large, `not-found`, and `io` for a Space with a store.
- `node_core::health` against recorded files: no control group with a limit, `kleya.slice` with one, a container whose `/proc/self/cgroup` is `0::/`, cgroup v1, a `memory.stat` without a line that is expected, a `memory.current` below the sum that is left out. No test fills memory or a disk.
- Synced credentials that end in 7,199, 7,200 and 7,201 seconds, that have ended, that were revoked, and that were replaced after their end.
- A readiness command that takes 2, 3 and 4 seconds, and one that never ends.
- A `statvfs` that does not return, through a fake: the answer comes within the limit, and a second request starts no thread.
- Ctrl-C while a Node does not answer ends the command within a second.
- `kleya status` on a host without bindings and without `kleyad` starts no `kleyad`.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Fold the Type changes into the four schemas. Those of pull request 2 are there already.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and update `.specs/README.md`.

- **Control socket.** The section and the types `NodeControlRequest` and `NodeControlReply` are on `main`, with a `health` that has only the revision.
- **Exit code `77` and the limit of a session** come from [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md). Nothing here depends on them.
- **`NODES_ASKED_AT_ONCE` and `NODES_ASKED_SECONDS`** are also used by `kleya task list` of [Let agents on a Node go on without the caller](2026-12-26-node_agent_jobs.md), which needs pull request 1 from here.
- **[Say what a launch waits for](2026-12-26-launch_progress.md)** gives the reasons for `not-ready`, `NODE_WAIT_HINT_SECONDS` and the answer `no-answer`. It also names paired Nodes that `kleya list` does not show; that stays. All of this is on `main`, and pull request 2 uses it.
- **[Give Space commands a profile, a quiet log and complete answers](2026-12-26-space_command_output.md)** shows workspaces and branches of one Space on all hosts. This change shows all Spaces of each host.
- **[Choose where the local store of a Space lies](merged/2026-12-26-local_store_location.md)** has added the place of the store to `Status` as `store_dir`. `store_volume.path` will be that place.

---

## Assumptions and open questions

**Assumptions**

- [Let agents on a Node go on without the caller](2026-12-26-node_agent_jobs.md) has a function in `kleya-noded` that lists the tasks of `task-list`. `health` counts those with the state `running` through it, not those that wait or are blocked, and `kleya task list` shows them. Without that change, `tasks` is absent.
- [Keep a lack of memory inside one session](2026-12-26-node_session_limits.md) puts the programs of a Node into `kleya.slice` with a `memory.max`. On a Node that was launched before it, the memory of the machine is shown.
- `Status` of a Space answers without waiting for the bucket. If it does not, that Space is `unknown` once the time is over.

**Decisions**

- *Ask the daemons that know.* **`kleya` puts the answer together, not the Node.** `kleya-spaced` already answers `Status` and `kleyad` its list. One report made by `kleya-noded` would need it to speak to the other two, and nothing could be shown while it is stopped.
- *The end of access is a matter of two hours.* **Shown always, a problem from then on.** Every grant is short by default, so an earlier limit would make each evening a problem.
- *A session is a number.* **Not a task and not named.** What should outlive the caller is a task.
- *No history, graphs, notifications or background check.* **Left out.** `kleya status` in a script or a scheduled job of the operator does what they would do here.
- *Free inodes.* **Left out.** XFS, which launched Nodes use, creates them as needed.
- *No count of processes that the kernel has ended.* **Left out.** It would stay a problem until the next reboot. The command that lost a process says so.

- *The provider is not asked.* **No line depends on its login.** `kleya list --provider NAME` is only named if the plugin is installed. So a handle is looked up among the pairings alone, and `4` for one with several matches does not occur.
- *A host that may only contribute.* **The earlier of two times.** Its `last_applied_at` was the later one of the contributions of others and of the shared data, so a lasting failure of one was hidden. The earlier one needs no new field. A host without a mount takes no contributions, and only the shared data counts there. A contribution that cannot be shown here, or a large one that takes longer than five minutes to arrive, is a `bucket` line too, with that reason.
- *Why a bucket is silent.* **`kleya-spaced` says so since this change was proposed.** It names one of five reasons, an expired login among them, and `kleya status` prints it with the command that helps. No field for a kind of failure is needed.
- *`kleya launch` and `kleya node harness` do not warn of a full disk or an access that ends.* **`kleya status` does.** With `--detach`, the start of a task says when access ends.
- *A Node that the provider took back is not recognised here.* **That needs the provider and its login.** The line names `kleya list --provider NAME`, which knows, and `kleya node revoke`.

**Open questions**

None.
