# Change: Name the writes that a Space has refused

**Status:** Merged · **Merged:** 2026-12-30 · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** [`spaces/specs/05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md), [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md), `space-nfs`, `kleya-spaced`, `kleya`

If `kleya-spaced` refuses a write, it will remember which file it was, in which workspace, and why. `kleya space ws flush` and `unmount` then name the files, `kleya space status` lists them until they are dealt with, and a flush of one workspace no longer fails because of a file in another one.

---

## Motivation

Programs write into the memory of the system, which sends the data to `kleya-spaced` later. If `kleya-spaced` refuses it then, the program may have ended long ago. The system remembers only that something was refused, and says so once, to whoever asks next.

An operator who ran agents on many Nodes saw this at the end of a piece of work:

```text
$ kleya space ws flush work agent-1
ERROR error=io: io error: the Space has refused some of what programs have written to it, which is not stored
$ kleya space status work --json | jq '.data | .lost_writes, .durability.workspaces[].state'
null
"clean"
```

The first command reports lost data. The second says at the same moment that all is well. Neither says which file, which workspace or which reason, and the second flush succeeds. An agent cannot tell whether to stop, to repeat the command or to go on. The operator compared the repository by hand and found nothing missing, but could not find out what had happened.

The cause is known only at one place, the server that answers the write, and nothing is kept there. A disk without room, a workspace that is read-only and a file that is too large are not even logged.

---

## Affected spec pages

| Page | Change |
|---|---|
| [`spaces/specs/01-domain-model.md`](../../spaces/specs/01-domain-model.md) | Four named limits |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | New section "Refused writes". The release of a workspace and "What is lost" refer to it |
| [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | `ws flush` names the files. `refused_writes` in `status` and `unmount` |
| [`cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md) | A refused write counts as the problem `edits` in `kleya status` |
| [`spaces/specs/canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | `RefusedWrite`, and two properties of two answers |

User documentation in the same delivery: [`docs/troubleshooting.md`](../../../docs/troubleshooting.md), [`docs/cli-reference.md`](../../../docs/cli-reference.md) and [`skills/using-kleya/SKILL.md`](../../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

> | `REFUSED_WRITES_MAX` | `64` | Files with a refused write that a daemon remembers (`space-core`) |
> | `REFUSED_WRITES_BYTES_MAX` | `8_192` | Length of all paths of refused writes in one answer, as JSON writes them. Those that do not fit are counted, so that `Status` stays below the size of a frame |
> | `REFUSED_WRITES_NAMED` | `3` | Files that one message names; the others are counted |
> | `REFUSED_WRITE_LOG_SECONDS` | `60` | Shortest time between two log lines about refused writes to the same file |

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Refused writes (Add, before "Teardown and grant expiry")

> ## Refused writes
>
> A program gets the answer to a write from the memory of the system. If the server refuses the data later, only a program that syncs the file is told. The server is the only one that knows the file and the reason, so it keeps both.
>
> **What counts.** Every `WRITE3` that the server answers with an error, with one of these reasons:
>
> | `reason` | Answer | Cause |
> |---|---|---|
> | `read-only` | `NFS3ERR_ROFS`, `NFS3ERR_ACCES` | The workspace is not held, is paused or was taken by another host, the grant does not permit the place, or the file is a published artifact |
> | `no-space` | `NFS3ERR_NOSPC` | The disk of the local store has no room |
> | `too-large` | `NFS3ERR_FBIG` | The file would be larger than `FILE_BYTES_MAX` |
> | `failed` | `NFS3ERR_IO` | The local store has failed, or the content of the file that the write changes could not be fetched |
>
> These do not count:
>
> - `NFS3ERR_JUKEBOX`, because the system sends the data again.
> - A write or a `COMMIT3` to a file that is deleted, or that has only a name beginning with `.nfs`, which a client gives a file that a program still has open. Nobody can read it any more. A file that a [restore](../../spaces/specs/05-loopback-nfs-and-recovery.md#restoring-and-deleting-a-quarantine) has replaced can get its name back, and then it is listed.
> - A write to `shared/claims/`. The program that makes a claim [waits for the answer](../../spaces/specs/02-namespace-and-vcs.md#coordination-in-shared).
> - Any write after the server is `Revoked`. `lost_writes` speaks of those.
> - A sync of the local store that fails, also for a `COMMIT3`. It is not about one file, nothing can be changed after it until the Space is mounted again, so the writes that fail then do not count either. The workspaces are [`failing`](../../spaces/specs/05-loopback-nfs-and-recovery.md#syncing-the-local-store). The commands below then name that reason.
>
> **What is kept.** One entry for each file, in the memory of the daemon: the path (the first one, if the file has several names), the workspace if it is below `ws/`, the reason of the last refusal, how many writes were refused, and the times of the first and the last. There are at most `REFUSED_WRITES_MAX` entries. Beyond that only their number is said, and these make a command fail like the others. The daemon keeps three numbers for each of them. An entry goes when the file is deleted or emptied, because the refused content is then no longer missing in it. Replacing a file, as most editors do, deletes the old one, and `cp` empties it first. If the server has a file as empty already, because all of its content was refused, Linux empties it with a change of only the modification time, and that counts too. A renamed file keeps its entry under the new name. The others stay until the daemon ends or the Space is unmounted. If the grant ends, `status` shows them as they were then, until the Space is attached again. A [local copy](../../spaces/specs/08-local-copy.md) has no server in between and no entries.
>
> **The log** gets a warning with the path, the workspace, the reason and the number at the first refusal, and then at most one in `REFUSED_WRITE_LOG_SECONDS` for each file. The path is there although the local store is encrypted. Control characters are escaped. systemd keeps the log on a launched Node (`journalctl -u kleya-spaced@<space>`). A daemon that `kleya` has started by itself, as on the machine of an operator, has nowhere to write it after its start.
>
> **Who is told.** A command that has the system write back first asks the server afterwards what it has refused. By then every write of that round is answered. Each entry with a refusal that no command has reported yet makes the command fail once with `Io` (74):
>
> - `ws flush`, `ws release` and `quarantine restore` fail for files of their workspace and for files outside `ws/`, which can be part of its repository. For a file of another workspace they go on and name it on stderr, if `status` lists it. It stays unreported for a command about that workspace. `ws flush` stores everything else first. The other two fail before they release or restore anything.
> - `unmount` and `daemon stop` fail for every file, in step 1 of the [teardown](../../spaces/specs/05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry), so nothing has changed. With `--force`, `--offline` or `--discard` they go on and name the files.
>
> What the daemon writes back by itself, for example before a takeover, reports nothing and leaves the entries as they are.
>
> The answer of the system is asked for too. If it says that something was refused and the server has only refused writes that do not count since the last such answer, nothing is missing and the command goes on. Linux tells everybody who had begun to ask before the first answer, so one refusal also explains the answers to commands that run at the same time. If the server has refused nothing at all, the command fails as before, and the message says that the system reports a write that `kleya-spaced` has not seen. macOS never says that a write was refused. There the entries of the server are the only source.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Teardown and grant expiry (Modify)

Current text:

> The kernel does not tell which files it concerns.

Becomes:

> The kernel does not tell which files it concerns. Those that the server has refused are in [`refused_writes`](../../spaces/specs/05-loopback-nfs-and-recovery.md#refused-writes), and `lost_writes` names up to `REFUSED_WRITES_NAMED` of them. What the kernel has not sent stays unknown.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → kleya space command mapping (Modify)

Current text:

> It waits neither for the gap between flushes nor after a failure.

Becomes:

> It waits neither for the gap between flushes nor after a failure. If the Space has [refused writes](../../spaces/specs/05-loopback-nfs-and-recovery.md#refused-writes) of this workspace that no command has reported yet, it stores everything else, names the files and exits `74`:
>
> ```text
> error=io: io error: 2 files of workspace 'agent-1' lack something that programs have written: 'target.log' (no room on the disk), 'src/a.rs' (no room on the disk). Everything else is stored. Look at these files, write them again and repeat the command
> ```
>
> Repeating it succeeds if nothing else was refused. The files stay in `refused_writes`.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → kleya space command mapping (Add, after the paragraph on `ws flush`)

> **`refused_writes`** in `status --json` and in the answer to `unmount` lists the files that [lack a refused write](../../spaces/specs/05-loopback-nfs-and-recovery.md#refused-writes), the latest first, at most `REFUSED_WRITES_MAX` and `REFUSED_WRITES_BYTES_MAX`, and `refused_writes_left_out` has the number of the others. Without `--json`, both commands, and `kleya terminate` for a Node, name up to `REFUSED_WRITES_NAMED` files on stderr, with the workspace, the reason and what to do: write the file again, or delete it. A program that has synced the file was told, and may have repaired it by writing the same place again. `kleya-spaced` cannot know that, so the message says "may lack".
>
> An earlier `kleya` cannot read an answer with these fields. They are left out while there is nothing to say.

### `.specs/cli/specs/01-command-tree.md` → What is a problem (Modify)

Current text:

> or lacks a workspace that could not be copied in; or `lost_writes` is set |

Becomes:

> or lacks a workspace that could not be copied in; `lost_writes` is set; or `refused_writes` is not empty |

The line for a Node has only the number of the files and names `kleya space status`, because the names are a text from the Node.

---

## Type changes

[`spaces/specs/canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) gets `RefusedWrite`:

```json
{
  "$defs": {
    "RefusedWrite": {
      "description": "A file that may lack something that a program has written to it.",
      "type": "object",
      "additionalProperties": false,
      "required": ["path", "workspace", "reason", "count", "first_at", "last_at"],
      "properties": {
        "path": { "type": "string", "minLength": 1, "description": "From the root of the Space." },
        "workspace": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }] },
        "reason": { "enum": ["read-only", "no-space", "too-large", "failed"] },
        "count": { "type": "integer", "minimum": 1 },
        "first_at": { "type": "integer", "minimum": 0 },
        "last_at": { "type": "integer", "minimum": 0 }
      }
    }
  }
}
```

The variants `status` and `unmounted` of `SpaceIpcResponse` get two optional properties: `refused_writes`, an array of 1 to 64 `RefusedWrite`, and `refused_writes_left_out`, an integer of at least 1. `kleya space status --json` always has both, as `[]` and `0` if there is nothing.

---

## Implementation notes

### What was looked at

- `WRITE3` is answered in one place, `nfs_proc::WRITE` in [`server.rs`](../../../crates/space-nfs/src/server.rs), from the result of `write` in [`vfs.rs`](../../../crates/space-nfs/src/vfs.rs). `check_write` there has the path already. The entry is made from that result, before the sync that a stable write waits for. `change_failed` logs only what becomes `NFS3ERR_IO`, without the path.
- `write_back` in [`teardown.rs`](../../../crates/space-daemon/src/service/teardown.rs) makes the message, and `sync_file_system` in [`os_mount.rs`](../../../crates/space-daemon/src/os_mount.rs) gets the answer of the system. On macOS it always answers `Stored`.
- Linux mounts with `hard`, so a slow server does not make a write fail. A refusal was therefore an answer of the server.
- v0.1.0-rc.9 writes one line without details into its log when this message is made. The operator searched the journal of the Node and found none. Why is not known, and the Node is gone. Pull request 1 therefore includes a check on a launched Node that a warning of `kleya-spaced` can be read with `journalctl`.

### Pull requests

1. **Remember and log.** The entries, their end, the log lines, and `refused_writes` in `status` and `unmount`.
2. **Name them.** The messages of `ws flush`, `ws release` and `unmount`, no failure for a file of another workspace, and the problem in `kleya status`.

### Tests

- Each reason through a real mount: a workspace that another host has taken over while a file is written, a store without room, a file at, one byte below and one byte above `FILE_BYTES_MAX`, a store that fails.
- A program that writes without a sync and ends. Then `ws flush` of its workspace names the file and exits `74`, a second one exits `0`, and `status` still has the entry. The same with the flush of another workspace in between, which exits `0` and names the file, and with a takeover in between, which reports nothing.
- The file is deleted, emptied, replaced or renamed after the refusal. Only after a rename does the entry stay, with the new path.
- A refused write to a deleted file, alone and beside another one.
- `REFUSED_WRITES_MAX` files, one fewer and one more. 64 files with paths of 1,000 bytes: `Status` still answers, also through `kleyad`, and counts those that it leaves out.
- A claim that is too large, and a sync that fails: no entry.
- A refused write, then `unmount --offline` and `--force`: both end the Space and name the file.
- A path with control characters, in the log, in the message and in `--json`.
- The end of a grant with a refused write: `lost_writes` names the file.
- Linux and macOS each.

---

## Merge plan

1. Apply each block to its page, and set the date of that page to that of the merge.
2. Fold the Type changes into the schema of the spaces.
3. Set the status here to `Merged`, add the date, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **[See the state of all Nodes at once](../2026-12-26-node_health.md)** and [Notice hosts of a Space with an older Kleya](https://github.com/antstanley/kleya/pull/162) change other rows of the table of problems. The order does not matter.

---

## Assumptions and decisions

**Assumptions**

- The system has sent everything and got every answer when its call to write back returns. That holds for `syncfs` on Linux. On macOS `sync` may return earlier. A refusal that comes later is then reported by the next command, and by `status`.
- An operator or an agent can write a file again. Kleya does not keep the refused data, because the reason is mostly that there is no room or no right to keep it.

**Decisions**

- *The server remembers, not the system.* **The system says once that something was refused, without a name.** Whoever asks first gets it, even if the file is in another workspace.
- *A new field.* **`refused_writes`, not `lost_writes`.** `lost_writes` is a sentence about the end of a grant, also for data that never reached `kleya-spaced`. A program can work with a list of files.
- *Fail once.* **The first command after a refusal fails, the next one does not.** A script that repeats a flush would otherwise never get on. `status` and `kleya status` go on naming the file.
- *Only the own workspace.* **A flush does not fail for a file of another workspace.** Its own files are stored, and that is what its exit code says.
- *Not kept over a restart.* **The entries are in memory.** A refused write mostly means that the store cannot take more, so the list could not be stored either. On a launched Node the log has the lines.
- *The path in the log.* **The log names the file.** The local store is encrypted, names included, and the log of the system is not. Without the path, the log could not say which file it was once the daemon has ended. It is written only when something was refused, and builds and agents write the same names into logs anyway.
