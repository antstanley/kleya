# Change: Choose where the local store of a Space lies, and move it

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces

`kleya space store move <name> <dir>` will put the local store of a Space into a directory of the user's choice, for example on another disk, and Kleya will remember that place. If there is a store already, with or without edits that are not in the bucket, it moves along. Only the store moves: the lock, the lease marks, the access record and the record of the place stay in one directory on the host that no environment variable changes, so every program finds the same store. If the place is not there, Kleya says so and does not begin an empty store elsewhere.

---

## Motivation

The store of a Space had to go from a full system disk to a USB volume, and nothing in Kleya helps with that. Only `XDG_STATE_HOME` moves it. That variable moves the state of other programs too, is inherited by what `kleya` starts, and has to be set for every command: a `kleya space mount` without it silently begins a second store at the old place. A symbolic link is refused, and should be. What worked was to unmount, copy `store/` and `lease-marks.json` by hand, compare, and mount with the variable set.

An unmount that deletes the store cannot be the way either. It kept the store, because macOS had written `._*` files into `repo/.git/refs`. [Keep macOS attribute files local](2026-12-26-macos_mount_files.md) already ends that: such files are never named by `status` and no longer keep a store. Nothing has to be added here. A stash or an unflushed edit still keeps a store, so a move has to take the store as it is.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../spaces/specs/05-loopback-nfs-and-recovery.md) | The place of the store, its checks, a place that is missing, the move |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `kleya space store move`; `<state_dir>` no longer follows `XDG_STATE_HOME` |
| [`spaces/specs/01-domain-model.md`](../spaces/specs/01-domain-model.md) | `StoreLocation`, `StorePlaceMarker`, limits |
| [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json) | The same, one request, one response, one field of `status` |
| [`core/specs/04-supervision-and-updates.md`](../core/specs/04-supervision-and-updates.md) | How `kleyad` finds stores |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) and [`02-cli-surface.md`](../02-cli-surface.md) | `store` in the lists of commands; `--json` |
| [`03-configuration.md`](../03-configuration.md) | Why the place is not in a configuration file |
| [`07-error-model.md`](../07-error-model.md) | Exit codes |
| [`08-testing.md`](../08-testing.md) | Coverage |

User documentation: [`docs/spaces.md`](../../docs/spaces.md) (a section "Put the local store on another disk"), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md) (without `XDG_STATE_HOME`), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) (each new message) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Retained local store (Modify)

Current text:

> Each Space has one local store per host, at `<state_dir>/<space>/store/`. It holds

Becomes:

> Each Space has one local store per host, at `<state_dir>/<space>/store/` or at the [place](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) that the user has chosen. It holds

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Place of the local store (Add)

A new section after "Retained local store":

> ## Place of the local store
>
> `<state_dir>/<space>/` is always at the same path on a host. It holds the lock, `lease-marks.json`, `access.signed` and, if the user has chosen another place for the store, `store-location.json` ([`StoreLocation`](../spaces/specs/canonical-types.schema.json)). Only `store/` lies elsewhere. The marks outlive a store and protect against an older bucket, so they do not depend on a disk that can be unplugged. The keys of the Space are in its key store and never move.
>
> **`store-location.json`** has two entries:
>
> | Entry | Meaning |
> |---|---|
> | `current` | The one place that counts. `null` is the default place, `<state_dir>/<space>/store/` |
> | `leftover` | A place where nothing counts: the unfinished target of a move, or the old store after one. It is to be deleted. Absent if there is none |
>
> Without the file, the default place counts. Only the daemon that holds `<state_dir>/<space>/lock` writes it, by an atomic rename that is synced with its directory. A file that cannot be read or has another `version` is an error, and never means the default place.
>
> **A chosen place** is the directory `<dir>/<space>/` with mode `0700`. It holds `store/` and `place.json` ([`StorePlaceMarker`](../spaces/specs/canonical-types.schema.json)) with a random `place_id`, which `store-location.json` has too. The marker is made only by `kleya space store move` and stays when a clean unmount deletes the store. So a place without a store is told apart from a disk that is not there:
>
> | At `<dir>/<space>/` | Meaning |
> |---|---|
> | The marker with the right `place_id`, and a store | The store of this Space |
> | The marker with the right `place_id`, and no `store.json` | There is no store. The next attach creates one here |
> | Nothing, an empty directory, another marker, a symbolic link on the path, another owner or mode | The place **is missing**. This includes a volume that is not mounted and whose mountpoint is an empty directory |
>
> **A missing place.** The daemon starts all the same, so that it can say what is wrong. As long as it has not opened the store, `Status`, `AttachGrant` and a plain `Unmount` fail with `Validation`. Nothing is created at the place, at its mountpoint or at the default place. Whoever asks whether the host has a store of the Space, such as `kleyad` after a restart, is told that it may have one. The place is looked at again with each request, so connecting the disk is enough.
>
> ```text
> the local store of space 'work' is at '/Volumes/usb/kleya/work', which is not there. It may have edits that are stored nowhere else. Connect the disk and repeat the command. If the store is at another path now, run `kleya space store move work <dir>`. If it is lost, `kleya space unmount work --discard` gives it up
> ```
>
> `unmount --discard` asks as usual and says that nothing can be deleted at the missing place. It then removes `store-location.json`, so that the default place counts again.
>
> **Two stores.** If `store-location.json` names another place, there is a `store.json` at the default place, and that is not the `leftover`, then an older Kleya has made it, or somebody has copied it. An attach is refused with both paths, and neither store is changed. The user sets the one at the default place aside with the `mv` command in the message. Once the other one is unmounted cleanly and so deleted, they can move it back and run `kleya space store move <name> --default`, which then takes it as it is. The next mount resumes it.
>
> **Checks.** On each use, the daemon checks what the table above says. When a place is chosen, it also checks this, on a thread of its own and for at most `STORE_PLACE_CHECK_TIMEOUT_SECONDS`, because a network volume may not answer:
>
> | Check | Reason |
> |---|---|
> | `<dir>` exists. Symbolic links on its path are resolved once, and the result is recorded | Kleya creates only `<dir>/<space>/`. If it created `<dir>`, a mistyped volume would become a directory on the system disk |
> | `<dir>/<space>/` does not exist or is empty, except for a [disk under another path](../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store) | Whatever is there belongs to somebody else, also the store of another host on the same disk |
> | The file system is APFS on macOS, and ext4, XFS or Btrfs on Linux | The store relies on `fsync`, atomic renames, modes and names that survive a power failure. FAT, exFAT, network file systems, FUSE, overlays and `tmpfs` lack one of these. The mount of a Space is NFS, so a place inside any Space is refused by the same rule |
> | `<dir>` is neither `<state_dir>` nor below it | It would collide with the directories of Spaces |
>
> An attach is refused if its mountpoint contains the place of the store or lies in it, because the mount would hide the store.
>
> **Volumes that ignore owners.** macOS mounts external volumes with `noowners` by default. Every user of the Mac then counts as the owner of every file, so mode `0700` protects nothing there. Such a volume is accepted, and `kleya` says once what that means: other users can copy, delete and replace the files. They cannot read content, and a changed record or extent fails its authentication. They can put back an older copy of the whole store, which nothing in it shows.
>
> **What is not encrypted.** Contents, file names, attributes and symbolic links are. Whoever has the disk sees the names of the Space and of this directory, `store.json` with the `SpaceId`, the salt and `flushed`, how many inodes and extents there are and of what size, the object keys of commit attestations that wait, and the times of all these files. On a disk that is carried around, that is more visible than on a system disk.
>
> **A place that vanishes while the Space is mounted.** Reads and writes of the store fail with `NFS3ERR_IO`, the next sync fails, and the store [takes no more changes](../spaces/specs/05-loopback-nfs-and-recovery.md#syncing-the-local-store). Chunks and extents are written only into directories that exist, so nothing is written to the disk below the mountpoint. A teardown looks for the marker before it deletes a store. If that is missing, the store counts as retained. The user connects the disk, ends the daemon with `kleya space unmount <name> --offline`, with `--force` if the mountpoint is busy, and mounts again. What was [synced](../spaces/specs/05-loopback-nfs-and-recovery.md#syncing-the-local-store) is there.
>
> **`XDG_STATE_HOME`.** Earlier versions kept everything of a Space below `$XDG_STATE_HOME/kleya/spaces/` if the variable was set. The daemon looks there when it starts with the variable set and without a `store-location.json`. If it finds a store, it takes the lock there too, so that no older daemon uses it, and takes the store over where it is:
>
> 1. It adds the lease marks to its own, the newer one for each lease and root, and copies `access.signed` if it has none.
> 2. It writes the marker, and then `store-location.json`, which names the place.
>
> If there is a store at the default place as well, it changes nothing and refuses as for two stores. Without a store there, it does only the first step. Files of another `SpaceId` than those of the default place are refused too. Once a place is recorded, the variable has no effect.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Moving the local store (Add)

A new section after "Place of the local store":

> ## Moving the local store
>
> `MoveStore` is carried out by the daemon that holds the lock of the Space, and only while it has not opened the store. It needs no grant and no key, because it copies files that stay encrypted. The bucket is not used, and nothing has to be stored there first.
>
> **A mounted Space is not moved.** The request is refused, and the message gives the commands: `kleya space unmount <name> --offline`, the move, and the mount. That unmount already has a rule for everything that can be in the way:
>
> | State | What happens |
> |---|---|
> | Open files, a busy mountpoint | The unmount fails and nothing has changed |
> | Data in the kernel's cache | Is written to the store first |
> | Unflushed edits, commit attestations, a stash, quarantines | Stay in the store and move with it |
> | Leases, also `strict` ones | Go on naming this host. Nothing runs out meanwhile, because nobody writes. If another host takes a workspace over, its edits go to quarantine at the next mount, as after any time offline |
> | Sessions of peers | End, and begin again with the mount |
> | A mount that a crashed daemon has left | Is not touched. The next attach removes it, as after any crash |
>
> A suspended Space is refused in the same way, because its daemon still has the store open. A Space without a store has nothing to copy, and the steps below only change the place.
>
> **Steps.** At every moment `current` names one whole store, or a place without one.
>
> | Step | After a crash or failure here |
> |---|---|
> | 1. Delete the `leftover` of an earlier move, if there is one. Check the new place. Add up the files to copy, and refuse if they and `STORE_RESERVE_BYTES` do not fit | The old store counts. Nothing is new |
> | 2. Record the new place as `leftover`, with a new `place_id` | The old store counts. The `leftover` does not exist yet |
> | 3. Create `<dir>/<space>/`, the marker and then `store/` | The old store counts. The next start or move deletes the `leftover` |
> | 4. Copy every file of the store, `store.json` last, and sync the files and directories. Read all of them back from the disk and compare them with the `BLAKE3` digests that were computed while copying | The same |
> | 5. In one replacement of `store-location.json`, make the new place `current` and the old one `leftover` | Either the old store counts or the new one. Both are whole and equal |
> | 6. Delete the old store, `store.json` first, then its marker and directory | The new store counts. The next start or move goes on with the deletion |
> | 7. Remove `leftover` from the record | The same, with nothing left to delete |
>
> - **What is copied.** Every regular file below `store/` except the chunk cache, `reserve` and a database that is still being created. An orderly end has deleted the first two already, and no content is only in the cache. A symbolic link or special file fails the move. If the store was left by a crash, its database is copied as it is, and is repaired when it is next opened, as it would have been in the old place.
> - **On the same volume,** step 4 makes a hard link for each file, which takes no space, and reads nothing back. If the file system refuses the first link because the place is on another volume, the files are copied. A rename would be simpler, but for a moment the store would be in a place that does not count.
> - **Before a store is opened,** a daemon that finds a `leftover` syncs `store-location.json` and its directory once more, so that a power failure cannot undo step 5 after new edits. If that fails, it opens nothing. If the sync in step 5 itself fails, the move ends with `Io` and neither store is deleted.
> - **Deleting a `leftover`** needs its marker with the recorded `place_id`, or an empty directory. Files at the default place need none. If it cannot be reached or deleted, that is a warning and holds up neither a mount nor a move. A move that needs the entry for itself names the path of the forgotten one, which the user can delete.
> - **A disk under another path.** If `current` is missing and `<dir>/<space>/` has its `place_id`, the disk or directory has only got another path. The daemon records the new path and copies nothing.
> - **No room on the system disk** for the few hundred bytes of the record fails step 2 or 5. The old store counts, and no edit is touched.
>
> **Progress and interruption.** `kleya` repeats `MoveStore` with the same target. Each is answered within `STORE_MOVE_ANSWER_SECONDS` with the state and the bytes done. With `cancel` the daemon stops copying, deletes the new place and answers `cancelled`, or `done` if step 5 is over. If nobody asks for `STORE_MOVE_ABANDONED_SECONDS` before step 5, it cancels the move by itself, so a killed `kleya` leaves no copy behind. `AttachGrant` returns `Io` during a move. A termination signal ends it like a crash, without a wait.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → NFSv3 correctness and mount parameters (Modify)

In the entry **Disk space**, current text:

> `FSSTAT3` reports the size of the volume holding the local store and counts cached chunks as free, and `STORE_RESERVE_BYTES` as not available.

Becomes:

> `FSSTAT3` reports the size of the volume holding the local store and counts cached chunks as free, and `STORE_RESERVE_BYTES` as not available. This and the rules below measure the volume through the open directory of the store, wherever it lies. If the volume is gone, they fail with `NFS3ERR_IO` instead of measuring the disk below its mountpoint.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Mount access control (Modify)

Current text:

> If the file system of the state directory gives the local store to another uid, `AttachGrant` returns `Validation`.

Becomes:

> If the file system on which the local store lies gives it to another uid, `AttachGrant` returns `Validation`.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Decisions (Modify)

Current text:

> - *One local store per Space and host.* **Keep it at a fixed path instead of one directory for each run.** A daemon then finds what an earlier one has left without a search, and two stores with edits of the same workspace cannot exist.

Becomes:

> - *One local store per Space and host.* **Keep it at one recorded place instead of one directory for each run.** A daemon then finds what an earlier one has left without a search, and a second store is refused instead of used.
> - *Only the store moves.* **The lock, the marks and the record of the place stay where every program looks.** They are small. A lock on a disk that can be unplugged would not keep two daemons apart.
> - *A marker in the place.* **An empty directory is never taken for the place.** A path alone cannot tell a new directory from the mountpoint of a disk that is not connected.
> - *Copy, switch, delete.* **One atomic replacement decides which store counts, also on the same volume.** Every other step can be repeated or undone without a look at the content.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> kleya space scratch <path|clean> <name>

Becomes:

> kleya space store move <name> (<dir> | --default) [--json]
> kleya space scratch <path|clean> <name>

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on **`--discard`**:

> **`store move`** puts the local store of the Space on this host into `<dir>/<name>/`, or with `--default` back to `<state_dir>/<name>/store/`, and makes that the place for all later mounts. `<dir>` has to exist. A store that is there moves along with every edit in it ([Moving the local store](../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store)), and without one only the place is recorded. The Space must not be mounted. `kleya` starts the daemon if none runs, and ends it again afterwards. The command asks nothing, because nothing can be lost: the old store is deleted only once the new one is complete, compared and in use.
>
> ```text
> $ kleya space unmount work --offline
> $ kleya space store move work /Volumes/usb/kleya
> copying 12.4 GiB to '/Volumes/usb/kleya/work' (volume '/Volumes/usb', apfs, 1.6 TiB free)
> this volume ignores owners: other users of this computer can delete or replace the files there, but not read their content
> copied 3.1 of 12.4 GiB
> comparing the copy
> the local store of space 'work' is at '/Volumes/usb/kleya/work'
> $ kleya space mount work
> ```
>
> The last line goes to stdout and everything else to stderr, with a line of progress every `STORE_MOVE_PROGRESS_SECONDS`. The volume is named so that a mistyped path is noticed. `--json` emits `JsonData` with `space_name`, `store_dir`, `copied_bytes` (`0` for links or without a store) and `leftover`, which is the path of an old store that could not be deleted, or `null`.
>
> | Outcome | Exit |
> |---|---|
> | The store is at the new place, or was there already. An old store that could not be deleted is a warning | `0` |
> | The Space is mounted or suspended, the present place is missing, there are two stores, or the new place fails a check. Nothing has changed | `2` |
> | This host has neither a configuration nor a state directory for the Space | `3` |
> | Copying or comparing failed, or there is too little room. The old store counts | `74` |
> | The record was replaced but could not be synced. Both stores are kept, and the message names both. Repeating the command settles it | `74` |
> | Interrupted. The old store counts and the copy is deleted. If the new one counted already, the command finishes with `0` | `130` |
>
> Repeating the command after any of these is safe. After an interruption the copy begins again.
>
> `kleya space status` shows the place as `store_dir=`, and `--json` as `store_dir`. If it is missing, the command fails with the [message](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) that says so, with or without a running daemon.
>
> **On a Node** the same command works in `kleya connect` or `kleya node exec`, for example to use an instance volume, and `kleyad` and the units find the place in `/var/lib/kleya/spaces/<name>/store-location.json`. An unmount takes the grant away, so the Space has to be attached again from the controller. `kleya space attach --node` and `kleya launch --space` cannot name a place. What is on an instance volume is lost when the instance is stopped, with every edit that is not in the bucket.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Modify)

Current text:

> (`<state_dir>` is `$XDG_STATE_HOME/kleya/spaces` or `~/.config/kleya/spaces`, `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`)

Becomes:

> (`<state_dir>` is `~/.config/kleya/spaces`, `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`, which is for tests; the [place of the store](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) is recorded in it)

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Decisions (Add)

> - *One command for the setting and the move.* **`store move` records a place also if there is nothing to move, and `init` and `mount` have no option for it.** Whoever changes a setting by itself expects the store to follow. With an option on `mount`, a mount could also find that it has to copy first.
> - *Unmount by hand.* **`store move` refuses a mounted Space instead of unmounting it.** The mount needs the root key and the options of the user again, and a command that fails between the two would leave a Space unmounted that nobody wanted to unmount.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

After `LocalStoreRecord`:

> - **`StoreLocation`** — plaintext `0600` file `<state_dir>/<space>/store-location.json` that says where the [local store](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) lies: `version` (`1`), `current` and an optional `leftover`. Each is a `StorePlace` with the absolute `path` of `<dir>/<space>` without symbolic links and its `place_id`, or `null` for the default place. The two are never the same place.
> - **`StorePlaceMarker`** — plaintext `0600` file `place.json` in a chosen place, holding `version` (`1`) and the random `place_id`.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

After `STORE_SYNC_THREADS`:

> | `STORE_PATH_BYTES_MAX` | `1_024` | Longest path of a chosen place |
> | `STORE_LOCATION_BYTES_MAX` | `16_384` | Largest `store-location.json` or `place.json` a host will read (16 KiB) |
> | `STORE_PLACE_CHECK_TIMEOUT_SECONDS` | `5` | Limit on looking at a place, whose volume may not answer |
> | `STORE_COPY_BUFFER_BYTES` | `1_048_576` | Read at once when a store is copied or compared (1 MiB) |
> | `STORE_MOVE_ANSWER_SECONDS` | `1` | Longest wait for an answer to `MoveStore` after the checks |
> | `STORE_MOVE_PROGRESS_SECONDS` | `5` | Time between two lines of progress |
> | `STORE_MOVE_ABANDONED_SECONDS` | `10` | Time without a request after which a move is cancelled |

### `.specs/core/specs/04-supervision-and-updates.md` → Rights to control units (Modify)

In the entry **Spaces with a local store**, current text:

> it looks for `/var/lib/kleya/spaces/<space>/store/` and starts the unit of each such Space that does not run.

Becomes:

> it looks in `/var/lib/kleya/spaces/<space>/` for a local store, or for the record of the [place](../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) of one, and starts the unit of each such Space that does not run. A place that is missing counts as a store, because it may have one.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> `kleya space init\|mount\|unmount\|status\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon`

Becomes:

> `kleya space init\|mount\|unmount\|status\|store\|ws\|quarantine\|scratch\|artifact\|creds\|verify-commit\|sign-commit\|exec\|gc\|recover\|members\|revoke\|rotate-keys\|daemon`

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Here and in the entry of `kleya space` under "`kleya node` and `kleya space`", current text:

> kleya space <init|mount|unmount|status|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>

Becomes:

> kleya space <init|mount|unmount|status|store|ws|attach|quarantine|scratch|artifact|creds|verify-commit|sign-commit|exec|gc|recover|members|revoke|rotate-keys|daemon>

### `.specs/02-cli-surface.md` → Output conventions (Modify)

Current text:

> `kleya node revoke --json`, `kleya space status --json`,

Becomes:

> `kleya node revoke --json`, `kleya space status --json`, `kleya space store move --json`,

### `.specs/03-configuration.md` → Precedence (Add)

After the paragraph that begins with "Operator config remains local.":

> Where the local store of a Space lies on this host is in neither file. `kleya space store move` records it in the state directory of the Space, where also programs without a configuration find it, such as the daemons of a Node. That directory does not follow `XDG_STATE_HOME`.

### `.specs/03-configuration.md` → Decisions (Add)

> - *The place of a local store is no setting to edit.* **A command records it.** An edited or removed line would point to another place while the store stays where it is. No file here could then be believed without a search for the store.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> So does a local store that cannot be used, for example because it is damaged or belongs to another Space; the message names its path.

Becomes:

> So does a local store that cannot be used, for example because it is damaged or belongs to another Space; the message names its path. The same holds if the place of the store is missing, if there are two stores, if a place is not suitable, and if `kleya space store move` finds the Space mounted. A move that fails while it copies, compares or records returns `Io` (74).

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the place of a local store: a missing place, an empty mountpoint and a foreign marker are refused by every command, and nothing is created anywhere; every program finds the same store with and without `XDG_STATE_HOME`; two stores are refused with both paths. Verify the move: after a crash at each step, a full disk and a damaged copy, exactly one whole store counts, every edit that is not in the bucket is in it, and the repeated command completes.

---

## Type changes

```json
{
  "$comment": "Folds into the spaces canonical-types.schema.json on merge. New: StorePlace, StoreLocation, StorePlaceMarker. SpaceIpcRequest and SpaceIpcResponse get the variants below in their oneOf. The variant 'status' of SpaceIpcResponse gets the required property store_dir, a string with minLength 1.",
  "$defs": {
    "StorePlace": {
      "description": "A place for the local store of one Space that the user has chosen.",
      "type": "object",
      "required": ["path", "place_id"],
      "additionalProperties": false,
      "properties": {
        "path": {
          "type": "string",
          "pattern": "^/",
          "maxLength": 1024,
          "description": "Absolute path of <dir>/<space> in UTF-8, without symbolic links. At most 1024 bytes."
        },
        "place_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "StoreLocation": {
      "description": "Plaintext store-location.json in the state directory of a Space. null stands for the default place.",
      "type": "object",
      "required": ["version", "current"],
      "additionalProperties": false,
      "properties": {
        "version": { "const": 1 },
        "current": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/StorePlace" }] },
        "leftover": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/StorePlace" }],
          "description": "A place where nothing counts and that is to be deleted. Absent if there is none, which is not the same as null."
        }
      }
    },
    "StorePlaceMarker": {
      "description": "Plaintext place.json in a chosen place.",
      "type": "object",
      "required": ["version", "place_id"],
      "additionalProperties": false,
      "properties": {
        "version": { "const": 1 },
        "place_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
      }
    },
    "SpaceIpcRequest": {
      "oneOf": [
        {
          "type": "object",
          "description": "Begin, follow or cancel a move of the local store.",
          "required": ["ipc_version", "kind", "dir"],
          "additionalProperties": false,
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "move-store" },
            "dir": {
              "type": ["string", "null"],
              "pattern": "^/",
              "description": "Directory that gets the directory of the Space. null for the default place."
            },
            "cancel": { "type": "boolean", "default": false }
          }
        }
      ]
    },
    "SpaceIpcResponse": {
      "oneOf": [
        {
          "type": "object",
          "description": "Answer to move-store.",
          "required": ["kind", "state", "store_dir", "done_bytes", "total_bytes"],
          "additionalProperties": false,
          "properties": {
            "kind": { "const": "store-move" },
            "state": { "enum": ["copying", "comparing", "done", "cancelled"] },
            "store_dir": { "type": "string", "minLength": 1, "description": "The place that counts now." },
            "done_bytes": { "type": "integer", "minimum": 0 },
            "total_bytes": { "type": "integer", "minimum": 0 },
            "volume": {
              "type": "object",
              "description": "The volume of the new place.",
              "required": ["mountpoint", "file_system", "available_bytes", "ignores_owners"],
              "additionalProperties": false,
              "properties": {
                "mountpoint": { "type": "string", "minLength": 1 },
                "file_system": { "type": "string", "minLength": 1 },
                "available_bytes": { "type": "integer", "minimum": 0 },
                "ignores_owners": { "type": "boolean" }
              }
            },
            "leftover": { "type": "string", "minLength": 1, "description": "Path of an old store that could not be deleted." }
          }
        }
      ]
    }
  }
}
```

A random `place_id` has the form of a `Blake3Digest`, 64 hexadecimal characters, and is not a digest of anything.

---

## Implementation notes

Two pull requests. The first is useful without the second.

### 1. The setting

`kleya space store move` for a Space without a store. If there is one, the command is refused (`2`) and asks for a clean `kleya space unmount`, which deletes the store if everything is stored.

- `crates/kleya-ipc/src/paths.rs`: `spaces_state_dir` loses `XDG_STATE_HOME`. A new `store_place(state_dir, space)` reads `store-location.json`, checks the place and returns the directory of the store, or why it cannot be used. `has_local_store` and `spaces_with_local_store` call it, and answer `true` for a missing place. `kleyad` (`supervision/spaces.rs`), `kleya` and `kleya-spaced` all come here, so none has rules of its own. `StoreLocation` and `StorePlaceMarker` live in this crate, because `kleyad` does not use `space-core`. Before a daemon has taken over a store below `XDG_STATE_HOME`, `store_place` returns that one, so that `status` is right too.
- `crates/space-daemon/src/local_store.rs`: `StoreDir` asks `store_place` instead of `LocalStoreRecord::store_dir`, before `open`, `record`, `has_store` and `delete`. `delete` treats "not found" as success today, so without the look for the marker a vanished volume would count as a deleted store. `EncryptedLocalStore::open_existing` must no longer create `upper/`.
- `crates/space-nfs/src/volume.rs`: `measure_volume_of` keeps the directory open and uses `fstatvfs`.
- `crates/space-daemon/src/run.rs`: the takeover from `XDG_STATE_HOME`, after `acquire_space_lock`. The worker needs no change: it reads only the marks, which are in `<state_dir>`. `space_unmount/mod.rs` in the tests of `kleya-cli` sets the variable and needs `HOME` instead.
- The file system and `MNT_IGNORE_OWNERSHIP` come from `nix::sys::statfs` without `unsafe`. ext2 and ext3 have the same number as ext4 and are accepted with it.
- `unmount --discard` for a missing place, the check of the mountpoint in `service/attach.rs`, `store_dir` in `status`, and the documentation.

### 2. The move

- A new `crates/space-daemon/src/store_move.rs` with the steps, called with `SpaceState::Detached` only, and with the `attaching` lock held. It runs on a blocking thread. Each step that changes a disk is followed by `crash_point()`, as in `local_store.rs`.
- Extents are copied by `STORE_SYNC_THREADS` threads. Before the comparison, Linux drops the pages of the copy from memory as `forget_cached` in `storage/disk.rs` does, and macOS reads with `rustix::fs::fcntl_nocache`. The database of the source is read in the same way, for the reason given there.
- On a Node, systemd starts the daemon again five seconds after an `unmount --offline`. `kleya` uses the one that answers, and starts one only if none does. It ends only a daemon that it has started, with an `Unmount` that has `offline` set. The one of systemd then gets the lock at its next attempt.

### Tests

Crash tests kill a child process at each `crash_point`, like `at_every_step` in `local_store/tests.rs`. After each one a store with an unflushed edit is opened at the place that counts, the edit is read, and the move is repeated until it completes.

| Test | Checks |
|---|---|
| `a_crash_before_the_target_is_recorded_changes_nothing` | Step 1 |
| `a_crash_after_the_target_is_recorded_leaves_the_old_store` | Step 2, before the directory exists |
| `a_crash_while_the_place_is_made_leaves_a_leftover_that_is_deleted` | Step 3: with an empty directory, and with the marker |
| `a_crash_while_files_are_copied_leaves_the_old_store` | Step 4: at each file, after `store.json`, before and after the comparison. Both with copies and with links |
| `a_crash_at_the_switch_leaves_one_store_that_counts` | Step 5: before and after the rename |
| `a_crash_while_the_old_store_is_deleted_leaves_the_new_one` | Steps 6 and 7: after `store.json`, halfway, and before the record is cleared |
| `a_switch_that_cannot_be_synced_deletes_nothing` | Step 5 with a failing sync, and an open that syncs again first |
| `a_full_disk_at_any_step_keeps_the_old_store` | Both disks full in turn. Room for one byte less than needed, exactly enough, and one more |
| `a_damaged_copy_is_noticed` | One byte changed in the database, in an extent and in `store.json` before the comparison |
| `an_interrupted_move_leaves_no_copy` | `cancel` in each state, and no request for `STORE_MOVE_ABANDONED_SECONDS` less one second, exactly that, and one more |
| `a_missing_place_is_never_replaced` | No directory, an empty one, another marker, a symbolic link, mode `0750`: `mount`, `status`, `unmount` and `store move` exit `2`, and a listing of both disks is unchanged |
| `a_disk_under_another_path_is_found` | Only the record changes. With both paths present it is refused |
| `two_stores_are_refused` | And the way out in the message ends with the edits of both |
| `a_volume_that_vanishes_keeps_its_edits` | On Linux with a loop device and `dmsetup`, as root and `#[ignore]`: nothing is written below the mountpoint, and synced edits are there afterwards |
| `the_state_directory_does_not_follow_the_environment` | `kleya`, `kleyad`, `kleya-spaced` and its worker with and without `XDG_STATE_HOME`; the takeover, with a crash at each step, older and newer marks, and a running older daemon |
| `an_unsuitable_place_is_refused` | `tmpfs`, an NFS mount, the state directory, a path of 1,024 and 1,025 bytes, a file, a directory with content, a mountpoint around the place |

By hand on a Mac, with the results in the pull request: a USB volume with `noowners` that is unplugged while the Space is mounted, and a move of a store of at least 10 GiB to it and back.

### Other change specs

| Change spec | Overlap |
|---|---|
| [`macos_mount_files`](2026-12-26-macos_mount_files.md) | Covers `._*` files. APFS stores attributes itself, so macOS writes none into a place |
| [`space_without_mount`](2026-12-26-space_without_mount.md) | `copy.json` stays in `<state_dir>/<space>/` and the plaintext copy stays where it is. A missing place is not "a `copy.json` without a store". The copy and the store can then be on two volumes, and each has to be measured |
| [`spaces_cache`](2026-12-26-spaces_cache.md) | Its directories are below `XDG_CACHE_HOME`, are no part of the store and do not move |
| [`space_repository`](2026-12-26-space_repository.md) | Changes the same lists of commands |
| [`space_command_output`](2026-12-26-space_command_output.md) | Its `profile` is in `SpaceConfig`, which goes to other hosts. A path of this host does not belong there |

---

## Merge plan

1. After pull request 1, apply the blocks for the place, without "Moving the local store" and the text on copying. After pull request 2, apply the rest. Set the `**Date:**` of each page.
2. Add the three types, the two variants and `store_dir` to [`canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json).
3. Set the status here to `Merged` with the date, move the file to `merged/`, correct its links, and move its entry in [`README.md`](../README.md).

Existing stores at the default place need nothing. An older `kleya-spaced` does not know `store-location.json` and would begin a store at the default place. The next newer one refuses that as two stores.

---

## Assumptions and open questions

**Assumptions**

- A user who has a store below `XDG_STATE_HOME` starts the first daemon of the new version with the variable still set. Without it, that store cannot be found, as today.
- `fsync`, `F_FULLFSYNC` and hard links work on an external APFS volume as on an internal one. Some USB enclosures confirm a sync before the data is safe, and nothing can tell.
- macOS can ask whether a program may use files on a removable volume. A refusal is an error of the operating system, and is reported as such with the path.
- The user mounts a disk at the same path each time, as macOS does unless another volume has the name. Otherwise `store move` records the new path.

**Decisions**

- *Where the setting lies.* **In the state directory of the Space, for one Space, written by a command.** `config.toml` and `spaces/<name>.json` can be edited without the store moving, `kleyad` and the daemons of a Node read neither, and `SpaceConfig` is sent to other hosts, which have other disks.
- *Drop `XDG_STATE_HOME`.* **The state directory is the same for every program.** A record in a directory that depends on the environment would be missed by whoever lacks the variable, and that is the failure to be ended. The cost is a takeover of stores that were made with it.
- *A list of accepted file systems.* **APFS, ext4, XFS and Btrfs.** A list of refused ones would accept every one that nobody has thought of. Adding one is a line and a test.
- *Accept `noowners`.* **Say what it means, and go on.** It is the default for external disks, and the content is encrypted. Refusing would exclude the case that this change is for.
- *Compare by reading back.* **It doubles the time and is not optional.** The old store may have the only copy of an edit and is deleted right after.
- *No place for a Node in `attach`.* **Run the command on the Node.** An instance volume loses unflushed edits when the instance stops, so choosing one should be a step of its own.

**Open questions**

- *Should `store move` unmount and mount a Space by itself?* It would save two commands. It needs the grant, the mountpoint and the lease mode of before, and a rule for each failure between them. **Recommendation:** not now. Add it as an option once the move has proven itself.
- *Is a default for all Spaces wanted, for example `[spaces] store_dir`?* It could only apply to Spaces that have no store and no record yet. **Recommendation:** no, until somebody has more than a few Spaces on one host.
- *Should a daemon end by itself when the place of its store vanishes?* Programs would then see a dead mount instead of errors. **Recommendation:** no. Files in the kernel's cache stay readable, and the user decides when to unmount.
- *Should HFS+ be accepted?* Older external disks have it. **Recommendation:** only after the simulated power failures have run on it.
