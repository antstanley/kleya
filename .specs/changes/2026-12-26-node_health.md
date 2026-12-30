# Change: See the state of all Nodes at once

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** cli, with additions to nodes, core and spaces

`kleya status` asks this host and every paired Node at the same time and prints what needs attention first: a disk or memory that is nearly full, access to a Space that ends soon, edits that are not stored, a Node that does not answer or runs another build. Below that comes one line for each host and one for each Space on it. The exit code tells a script whether all is well, something needs attention, or a Node could not be asked. A Node that is slow or gone does not hold up the others, because `kleyad` serves requests to different Nodes at the same time. Pull requests 1 and 2 are done, and `kleya status` is on `main`. Their text is in the spec pages, which have changed since, and is no longer repeated here. The command shows disk, memory and load of the operator's own machine only. What a Node says about its own, and when its synced credentials end, is still to come.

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
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | [Status of all hosts](../cli/specs/01-command-tree.md#status-of-all-hosts): what a Node says about itself, two new kinds of problem, one more request |
| [`02-cli-surface.md`](../02-cli-surface.md) | What `kleya status` shows |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | What `health` measures |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Two more facts in `Status` |
| [`08-testing.md`](../08-testing.md) | The tests |
| The schemas of [`cli`](../cli/specs/canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json) and [`spaces`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: [`docs/nodes.md`](../../docs/nodes.md#see-how-all-nodes-are) (disk, memory and load are now those of each host), [`docs/spaces.md`](../../docs/spaces.md) (credentials that end), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) (run `kleya status` before starting long work, and on a Node to see its own disk).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

All blocks for `01-command-tree.md` are in the section "Status of all hosts". The number of the pull request that brings a block is in brackets.

### `.specs/cli/specs/01-command-tree.md` → Status of all hosts (Modify) [3]

Current text:

> ```text
> host	dev	problem	-	-	-	-
> host	dev-2	ok	-	-	-	-
> ```

Becomes:

> ```text
> host	dev	problem	disk 61%	memory 71%	load 14.2/16	3 sessions
> host	dev-2	ok	disk 22%	memory 12%	load 0.1/8	idle
> ```

With pull request 5, the last column of `dev` becomes `3 sessions, 2 tasks`.

Current text:

> Disk, memory and load are those of this host: a Node does not report its own yet, and the last column, for its running work, is `-` for every host.

Becomes:

> The last column has the running work of a Node, and is `-` for this host.

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify) [3, 4 and 6]

Current text:

> | `disk` | Of a volume, less than

Becomes [4]:

> | `disk` | Of a volume, also that of the local store of a Space, less than

After the row `access-ends` [6]:

> | `credentials-end` | The [credentials for the MCP servers of a Library](../11-credentials-and-sso.md#credentials-for-the-servers-of-a-library) on a Node end in less than `STATUS_END_SECONDS`. Or they have ended, and nobody has sent or revoked any since, or changed the Library |

The same row, with this added [4]:

> The credentials [synced to a Space](../11-credentials-and-sso.md) end in less than `STATUS_END_SECONDS`, and before its grant. Or they have ended, and nobody has synced or revoked any since

After the row `revision` [3]:

> | `not-ready` | The Node refuses programs. The text has its [reason](../nodes/specs/01-protocol-and-readiness.md) |

Current text:

> A fact that a host should have given and did not, such as the status of one Space, is an `unknown` line of its own.

Becomes [3]:

> A fact that a host should have given and did not, such as its disk or the status of one Space, is an `unknown` line of its own.

### `.specs/cli/specs/01-command-tree.md` → Asking (Modify) [3 and 4]

A new item at the end [3]:

> 4. `health` to `kleya-noded`, if it is registered and of the same build. This comes last: `kleyad` cannot know whether a request to a capability only asks, so it finishes one even if the asker has left, and serves nobody else for this Node meanwhile. A `kleya-noded` that hangs would hide the Spaces.

Current text:

> This works on a Node that is not ready, starts no program, and does not wait for a session of `kleya/node/1`.

Becomes [3]:

> This works on a Node that is not ready, starts no program except the readiness command that a Node may be configured with, and does not wait for a session of `kleya/node/1`.

Current text:

> **This host** is measured by `kleya` itself, within

Becomes [3]:

> **This host** is measured by `kleya` itself with the same code as on a Node, within

Current text:

> The disk of a store at another place is not measured.

Becomes [4]:

> The volume of the store is the one that its daemon names. Without a daemon it is not measured.

### `.specs/cli/specs/01-command-tree.md` → What a Node can do (Modify) [3]

Current text:

> One that is too large, not valid or for another Space is `unknown` for that part.

Becomes:

> One that is too large, not valid or for another Space is `unknown` for that part. Percentages are computed by `kleya`.

Current text:

> disk, memory, load, builds and the names of Nodes are never sent

Becomes:

> disk, memory, load, the number of programs, builds and the names of Nodes are never sent

### `.specs/cli/specs/01-command-tree.md` → Assumptions and open questions (Add) [3 and 5]

Under Decisions [3]:

> - *Count of sessions.* **No names of programs.** An argument can contain a secret.

With pull request 5, it is about sessions and tasks, and adds that `kleya task list` has the names of tasks.

### `.specs/02-cli-surface.md` → `kleya launch`, `kleya list`, `kleya status`, `kleya connect`, `kleya terminate` (Modify) [3]

Current text:

> what needs attention, then disk, memory and load of this host, and on every host the Spaces and when access ends.

Becomes:

> what needs attention, then disk, memory, load, running work, Spaces and when access ends.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Modify) [3]

Current text:

> `health` returns the revision.

Becomes:

> `health` returns the revision and the state of the Node, as described in [Health](../nodes/specs/01-protocol-and-readiness.md).

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Health (Add) [3, 4, 5 and 6]

A new section after "Control socket":

> ## Health
>
> `kleya-noded` measures when it is asked, and keeps nothing. It takes at most `HEALTH_MEASURE_SECONDS` (3), and a value that it does not have by then, or cannot read, is absent from the answer. `volumes` is an empty list then, because every host has a volume.
>
> | Value | Linux | macOS |
> |---|---|---|
> | Volumes | `statvfs` of the home directory and `/tmp`, each with the number of its device, so that one volume counts once. Free is what an unprivileged user can still write | The same |
> | Memory | The tightest of these: `MemTotal` and `MemAvailable` of `/proc/meminfo`, and each control group from that of the measuring process upwards that has a `memory.max` | Total and available memory of the system |
> | Load | The first number of `/proc/loadavg`, and the number of processors | The same from the system |
> | Readiness | The result of the [probe](../nodes/specs/01-protocol-and-readiness.md), with its reason | The same |
> | Work | The number of programs that `kleya node exec`, `kleya node harness` and `kleya connect` have started and that still run (`sessions`) | The same |
>
> - **Memory of a control group.** Used is `memory.current` without `active_file`, `inactive_file` and `slab_reclaimable` of `memory.stat`, because the kernel gives these up before it ends a process. What is in a `tmpfs` counts as used. For `kleya-noded` on a launched Node this finds the limit of `kleya.slice`. `kleya status` that runs in a session there finds that of [its session](../nodes/specs/03-process-io-and-terminals.md). In a container it finds that of the container, where `/proc/meminfo` shows the whole machine.
> - **Readiness.** The probe is that of `Check`, and it can start the readiness command of the Node. If it takes longer than the limit, the answer has no `readiness`, and `kleya` shows an `unknown` line.
> - **A volume that hangs.** `statvfs` runs on a thread of its own, and there is never more than one. A request waits for that of an earlier one, and if it does not end in time, the volumes are absent. No path below the mount of a Space is measured.
> - **Used above the limit.** A control group can use more than its limit for a moment, for example after somebody has lowered it. It then counts as full. A machine cannot, so `kleya` treats such an answer as not known.

Added to it [4]: `kleya-spaced` reports the volume of its local store itself. Added to "Work" [5]: the number of running tasks.

A row and an item for the credentials of a Library [6]:

> | Credentials of the Library | When those for its [MCP servers](../11-credentials-and-sso.md#credentials-for-the-servers-of-a-library) end, or have ended (`library_credentials_expire_at`). Absent if the Node has got none | The same |

> - **Credentials that have ended.** `kleya-noded` wipes them and keeps only the time. `kleya library creds revoke`, new credentials, another Library or none, and the end of the daemon drop it. `kleya library status` finds a Library that was changed by other means. If the clock was set back, the time is that of the wiping.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify) [4]

Current text:

> `Status` carries that `SpaceGrant` as `grant`, and `--json` has its `role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` without one.

Becomes:

> `Status` carries that `SpaceGrant` as `grant`, and `--json` has its `role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` without one. `Status` also has `credentials_expire_at`, the end of the last synced credentials, and `store_volume`, the size and free space of the volume with the local store. `kleya space status` prints both, and `--json` has them under the same names, or `null`. No value of a credential and no name of a variable is in the answer. When synced credentials end, the daemon wipes them and keeps this time, so that `status` can say that they have ended. `kleya space creds revoke`, a new packet, and the end of the daemon drop it.

### `.specs/08-testing.md` → Regression coverage (Modify) [3 and 4]

The item on `kleya status` also names a Node that is not ready, that has a full disk, and that sends numbers which cannot be, and synced credentials that end, have ended, or were revoked.

---

## Type changes

`HostStatus`, `VolumeSpace` and `NodeHealth` are in the schemas already. What is left:

In [`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json), for `HostStatus`:

- `kind` of a problem gets `not-ready` (pull request 3) and `credentials-end` (6, also used by 4).
- `health` loses the description "Only of this host." (3).
- An item of `spaces` gets two optional properties (4): `credentials_expire_at` (an integer, at least 0) and `store_volume` (a `VolumeSpace` of the global schema).

In [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json), the variant `health` of `NodeControlReply` gets `NodeHealth` as the required property `health`, and `NodeHealth` gets four optional ones. `sessions` and `readiness` come with pull request 3, `tasks` with 5, and `library_credentials_expire_at` with 6. `kleya` leaves them out for this host:

```json
{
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
  "tasks": { "type": "integer", "minimum": 0 },
  "library_credentials_expire_at": { "type": "integer", "minimum": 0 }
}
```

In [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), the variant `status` of `SpaceIpcResponse` gets two optional properties: `credentials_expire_at` (an integer, at least 0) and `store_volume` (a `VolumeSpace`).

---

## Implementation notes

### What was looked at

- **Memory, on Amazon Linux 2023 with kernel 6.18.** While other builds ran, `memory.current` of `kleya-noded.service` was 19.3 GB, of which 16.7 GB were `active_file` and `inactive_file`. Leaving out only `inactive_file`, as some tools do, would have reported 15.2 GB as used, on a machine where 27 of 32 GB were available. The files are readable without privileges.

### Pull requests

1. **One lock for each Node.** Done. A Node that is gone holds up no request to another one ([Inbound dial fairness and connection parking](../core/specs/02-transport-and-alpn-router.md)).
2. **`kleya status`** with everything that existed already. Done. A Node shows `-` for the rest. It also brought `node_core::health` for this host, and the rule for a bucket that is silent.
3. **`health`.** Disk, memory, load, readiness and sessions of Nodes. This is the part that operators miss most: the full disk and the lack of memory of the motivation were on Nodes, where `kleya status` shows `-` today. `kleya-noded` measures with `node_core::health`, which `kleya` uses for its own host already. `answer_control` in [`bus.rs`](../../crates/node-daemon/src/bus.rs) answers `health`, and a control request may take 10 seconds there, which is more than `HEALTH_MEASURE_SECONDS`.
4. **`credentials_expire_at` and `store_volume`** in `Status`, and the problem `credentials-end`.
5. **Tasks**, once [Let agents on a Node go on without the caller](2026-12-26-node_agent_jobs.md) is there. Pull requests 3 and 4 do not wait for it.
6. **`library_credentials_expire_at`** in `NodeHealth`, for the credentials of the MCP servers of a Library. After pull request 3.

- The constants are in `limits.rs` of `kleya-core` already. A compile-time assertion is added: `HEALTH_MEASURE_SECONDS` is less than the time limit of a control request in `kleya-noded`.
- `kleya status` does not ask a Node of another build for `health`. A command that sends secrets does, if `KLEYA_ALLOW_REVISION_MISMATCH=1` admits that build, to learn whether it can take them ([Secrets for programs](../11-credentials-and-sso.md#secrets-for-programs)). v0.1.0-rc.9 can, and its answer lacks the new required property. So this check looks only at `kind`.

### Tests

- The existing tests on disk and memory also with the answer of a Node. 7,199, 7,200 and 7,201 seconds left for synced credentials; credentials that have ended, that were revoked, and that were replaced after their end; credentials that end after the grant.
- A fake Node with: free above total, `NaN` and negative load, more memory used than there is, a path with a line feed, a reason of 200 and 201 characters, and a frame that is too large.
- A readiness command that takes 2, 3 and 4 seconds, and one that never ends.
- A `statvfs` that does not return, through a fake: the answer comes within the limit, and a second request starts no thread.
- A Node whose `kleya-noded` does not answer: its Spaces are shown all the same.

---

## Merge plan

1. Apply each block to its page with its pull request, and set the date of that page to that of the merge. The text of pull requests 1 and 2 is there already and is not applied again.
2. Fold the Type changes into the three schemas.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and update `.specs/README.md`.

- **Control socket.** The section and the types `NodeControlRequest` and `NodeControlReply` are on `main`, with a `health` that has only the revision.
- **[Notice hosts of a Space with an older Kleya](https://github.com/antstanley/kleya/pull/162)** changes the rows `revision` and `bucket` of "What is a problem", and [Refreshing non-persistent AWS credentials](https://github.com/antstanley/kleya/pull/149) the row `access-ends`. This change touches none of the three. The second also adds the end of the credentials for the bucket, `s3_credentials_expires_at`. Those are other credentials than the synced ones of `credentials_expire_at`.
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
- *Why a bucket is silent.* **`kleya-spaced` says so since this change was proposed.** It names one of six reasons, an expired login among them, and `kleya status` prints it with the command that helps. No field for a kind of failure is needed.
- *`kleya launch` and `kleya node harness` do not warn of a full disk or an access that ends.* **`kleya status` does.** With `--detach`, the start of a task says when access ends.
- *A Node that the provider took back is not recognised here.* **That needs the provider and its login.** The line names `kleya list --provider NAME`, which knows, and `kleya terminate`, which asks before it removes the record.

- *`kleya status` also says when the credentials for the MCP servers of a [Library](2026-12-26-node_library.md) end.* **In a small pull request after pull request 3.** `kleya library creds sync` came after this proposal, and nothing shows when its credentials end. `kleya-noded` knows the time: `NodeHealth` gets it as `library_credentials_expire_at`, and the problem `credentials-end` covers it.

**Open questions**

- None.
