# Change: Choose where the local store of a Space lies, and move it

**Status:** Merged · **Merged:** 2026-12-26 · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** spaces, with additions to configuration, core, cli and testing

`store_dir` under `[spaces]` in `config.toml` says in which directory the local stores of Spaces lie, for example on another disk, and `store_dir` under `[spaces.<name>]` will say it for a single Space. Kleya will also keep a small record of where each store really is. If the two differ and there is a store, a mount will stop, show both places and name the command that moves the store: `kleya space store move <name>`. Only the renewal of a mounted Space's grant will go on, with the same message. Only the store moves: the lock, the lease marks, the access record and the record of the place stay in one directory below the home directory, which `XDG_STATE_HOME` no longer changes, so every program finds the same store. If the place is not there, Kleya will say so and begin no store anywhere else.

The user decided on 2026-12-26 that the place is a setting, that a record is kept beside it, that a move is started by a command without a path, that a mount stops at a difference and at a missing disk, and that nothing is asked at the first mount. The rest was decided by the author of this document. [Decisions](#assumptions-and-open-questions) says which is which.

---

## Motivation

The store of a Space had to go from a full system disk to a USB volume, and nothing in Kleya helps with that. Only `XDG_STATE_HOME` moves it. That variable moves the state of other programs too, is inherited by what `kleya` starts, and has to be set for every command: a `kleya space mount` without it silently begins a second store at the old place. A symbolic link is refused, and should be. What worked was to unmount, copy `store/` and `lease-marks.json` by hand, compare, and mount with the variable set.

An unmount that deletes the store cannot be the way either. It kept the store, because macOS had written `._*` files into `repo/.git/refs`. [Keep macOS attribute files local](../2026-12-26-macos_mount_files.md) already ends that: such files are never named by `status` and no longer keep a store. Nothing has to be added here for that. A stash or an unflushed edit still keeps a store, so a move has to take the store as it is.

---

## What the user does

To use another disk, for one Space or for all, the user writes the line and then moves each store that exists:

```toml
[spaces]
store_dir = "/Volumes/usb/kleya"      # all Spaces, one directory each

[spaces.docs]
store_dir = "~/kleya-stores"          # only the Space 'docs'
```

```text
$ kleya space unmount work --offline
$ kleya space store move work
$ kleya space mount work
```

A Space without a store needs no move: the next mount makes its store at the new place and prints where. If the user forgets the move, the mount [stops and names it](../../spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`03-configuration.md`](../../03-configuration.md) | `[spaces]`: form, names, validation, paths, and who reads it |
| [`canonical-types.schema.json`](../../canonical-types.schema.json) | `SpacesCfg`, `SpaceStoreCfg`; `spaces` in `Config` |
| [`spaces/specs/05-loopback-nfs-and-recovery.md`](../../spaces/specs/05-loopback-nfs-and-recovery.md) | The place of the store, its record and checks, a difference, a place that is missing, a store of an earlier version, the move |
| [`spaces/specs/06-ipc-and-daemon.md`](../../spaces/specs/06-ipc-and-daemon.md) | `kleya space store move`; what `mount` and `status` do with the setting; `<state_dir>` no longer follows `XDG_STATE_HOME` |
| [`spaces/specs/01-domain-model.md`](../../spaces/specs/01-domain-model.md) | `StoreLocation`, `StorePlace`, `StorePlaceMarker`, limits |
| [`spaces/specs/canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) | The same, two requests, two responses, one field of `status` |
| [`core/specs/04-supervision-and-updates.md`](../../core/specs/04-supervision-and-updates.md) | How `kleyad` finds stores |
| [`cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md) and [`02-cli-surface.md`](../../02-cli-surface.md) | `store` in the lists of commands; `--json` |
| [`07-error-model.md`](../../07-error-model.md) | Exit codes |
| [`08-testing.md`](../../08-testing.md) | Coverage |

User documentation: [`docs/spaces.md`](../../../docs/spaces.md) (a section "Put the local store on another disk"), [`docs/configuration.md`](../../../docs/configuration.md) (`[spaces]` in the annotated `config.toml`, and no `XDG_STATE_HOME`), [`docs/cli-reference.md`](../../../docs/cli-reference.md), [`docs/troubleshooting.md`](../../../docs/troubleshooting.md) (each new message) and [`skills/using-kleya/SKILL.md`](../../../skills/using-kleya/SKILL.md). The repository has no separate example file; the annotated `config.toml` in `docs/configuration.md` serves as one. [`CHANGELOG.md`](../../../CHANGELOG.md) gets the [step for the update](#for-the-update).

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/03-configuration.md` → Precedence (Add)

After the paragraph that begins with "Operator config remains local.":

> **`[spaces]`** says where the local stores of Spaces should be on this host. Only `kleya` reads it. It passes the directory for one Space to the daemon of that Space when it mounts it or moves its store, and the daemon [records](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) where the store is. `kleya-spaced`, its worker and `kleyad` read no configuration file and work from that record alone. `kleya` never changes the configuration file.
>
> With `--config` or `KLEYA_CONFIG`, two commands can see different settings. Each compares its own with the record, so at most one agrees with it while there is a store. The other stops and names the file that it has read. While there is no store, the command that mounts first decides.

### `.specs/03-configuration.md` → Canonical schema (Modify)

In the example, current text:

> bin_dir = "~/.local/bin"
>
> [credentials]

Becomes:

> bin_dir = "~/.local/bin"
>
> [spaces]
> # Directory for the local stores of all Spaces. Each gets a directory of its own in it.
> store_dir = "/Volumes/usb/kleya"
>
> [spaces.docs]
> # The same for the Space "docs" alone.
> store_dir = "~/kleya-stores"
>
> [credentials]

### `.specs/03-configuration.md` → Canonical schema (Modify)

Current text:

> on `default_provider`, `capabilities`, `credentials`, and `providers`, while keeping

Becomes:

> on `default_provider`, `capabilities`, `spaces`, `credentials`, and `providers`, while keeping

### `.specs/03-configuration.md` → Canonical schema (Add)

At the end of the section:

> **Names in `[spaces]`.** The table has settings for all Spaces and one table for each Space that needs its own. The two cannot be confused: every setting directly in `[spaces]` has an underscore in its name, and the name of a Space cannot have one (`^[a-z0-9][a-z0-9-]{0,62}$`). A later setting follows the same rule. A key that is neither a known setting nor a valid name is refused, and so are an unknown field in the table of a Space and a duplicate key. A table for a Space that this host does not know is no error, because the Space can be created later. `[spaces.default]` is the table of a Space with that name and not a default for all.

### `.specs/03-configuration.md` → Built-in defaults (Add)

After `capabilities.bin_dir`:

> | `spaces.store_dir` | not set | Directory that has a directory for each Space, with its local store. Without it the store is in the [state directory](../../spaces/specs/06-ipc-and-daemon.md#daemon-lifecycle-and-unmounted-worker-mode) of the Space, `~/.config/kleya/spaces/<name>/` |
> | `spaces.<name>.store_dir` | `spaces.store_dir` | The same for one Space. Its store is in `<store_dir>/<name>/`, too |

### `.specs/03-configuration.md` → Validation (Add)

After the entry on `capabilities.bin_dir`:

> - `spaces.store_dir` and `spaces.<name>.store_dir` each begin with `/` or `~/` and have no control characters, so that every path in a message can be pasted into a shell. A relative path is refused, because `kleya` runs in many directories. Whether the directory exists is not looked at here, so a disk that is not connected fails no other command.

### `.specs/03-configuration.md` → Shell expansion (Modify)

Current text:

> expands a leading `~/` in `capabilities.bin_dir` using `HOME`.

Becomes:

> expands a leading `~/` in `capabilities.bin_dir`, `spaces.store_dir` and `spaces.<name>.store_dir` using `HOME`. If `HOME` is not set, a `store_dir` with `~/` is refused when a command needs it.

### `.specs/03-configuration.md` → Assumptions and open questions, Decisions (Add)

> - *Where the store should be, not where it is.* **`store_dir` is a wish, and a record in the state directory is the fact.** An edited or removed line cannot move a store. With both, Kleya notices the difference and says what to do, instead of beginning an empty store at the new place.
> - *An underscore in every setting of `[spaces]`.* **Names of Spaces and of settings share one table.** This keeps the file short. A table of its own, such as `[spaces.by_name.<name>]`, would also be free of conflicts, but longer in every file for a conflict that the rule rules out.
> - *`<dir>/<name>/` for one Space too.* **Both settings mean the same directory.** A line can go from one table to the other without a move, and two Spaces that name one directory do not collide.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Retained local store (Modify)

Current text:

> Each Space has one local store per host, at `<state_dir>/<space>/store/`. It holds

Becomes:

> Each Space has one local store per host, at `<state_dir>/<space>/store/` or at the [place](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) that the user has chosen. It holds

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Place of the local store (Add)

A new section after "Retained local store":

> ## Place of the local store
>
> `<state_dir>/<space>/` is at the same path for every program that the owner starts. It holds the lock, `lease-marks.json`, `access.signed` and `store-location.json` ([`StoreLocation`](../../spaces/specs/canonical-types.schema.json)). Only `store/` can lie elsewhere. The marks outlive a store and protect against an older bucket, so they do not depend on a disk that can be unplugged. The keys of the Space are in its key store and never move.
>
> The store is in `<dir>/<space>/store/`. `<dir>` is `store_dir` of the [configuration](../../03-configuration.md#canonical-schema), and `<state_dir>` without one. `<dir>/<space>/` is the **place** of the store, and `<state_dir>/<space>/` the default place. A `store_dir` that names `<state_dir>` means the default place as well, so that one Space can stay there while the others do not.
>
> **`store-location.json`** says where the store really is. It has:
>
> | Entry | Meaning |
> |---|---|
> | `current` | The one place that counts: `"default"`, or a place that the user has chosen |
> | `leftover` | A place where nothing counts: the unfinished target of a move, or the old store after one. It is to be deleted. Absent if there is none |
> | `takeover` | A place that is being [taken over](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version). It does not count yet and is never deleted. Absent if there is none |
>
> Only a program that holds `<state_dir>/<space>/lock` writes the file: into a new file that is synced, renamed over the old one, and followed by a sync of the directory. A file that cannot be read or has another `version` is an error, and never means the default place. The message names the file. Without the file, the default place counts, and the daemon records that before it opens a store.
>
> **Who compares.** `kleya space mount` passes the setting to the daemon with `use-store-dir` before it asks for its keys. The daemon compares it with the record while it holds the lock, and `AttachGrant` then goes by the record alone. A daemon that starts without `kleya`, by systemd or [`kleyad`](../../core/specs/04-supervision-and-updates.md#rights-to-control-units), and a grant that comes from the controller of a Node, never meet a setting. The setting agrees with the record if `<dir>` is the directory that has `current` in it. Both are compared by device and inode, because one directory can have several paths, for example in another case on APFS. A `<dir>` that is not there agrees with nothing.
>
> **Every combination.** The first row that fits decides. "Is there" means that the place is not [missing](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store). The default place is always there. "The same" in the last column is the result of the third one.
>
> | | The record and the stores | The setting | `use-store-dir`, for a mount | `MoveStore` |
> |---|---|---|---|---|
> | 1 | The record cannot be read | Any | Fails and names the file | The same |
> | 2 | `current` is missing | Names a place that is not missing itself and has the marker of `current` | The [disk has another path](../../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store). Records it, copies nothing, and reads the table again | The same |
> | 3 | `current` is missing | Any other | Fails with the message for a missing place | The same |
> | 4 | `current` has a store, and the default place has one that is not an equal `leftover` | Any | Fails: [two stores](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) | The same |
> | 5 | `current` has no store, and the default place has one | Any | The default place becomes `current`, and the place that was `current` becomes `leftover`. The table is read again | The same |
> | 6 | `takeover` is recorded | Names that place | Finishes the [takeover](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version). The table is read again | The same |
> | 7 | `takeover` is recorded | Any other | Removes it from the record, and its marker if the place can be reached. The table is read again | The same |
> | 8 | `current` is there | Agrees | Goes on. The attach creates a store that does not exist | Nothing to do |
> | 9 | `current` has a store | Names a place that has a store too, without a marker or with the marker of `current` | Fails: two stores | The same |
> | 10 | `current` has a store | Names any other place, also one that is not there or not suitable, or has only [files of an earlier version](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version) | Answers `differs` with both places and changes nothing. The mount stops, unless the Space is mounted and only its grant is renewed | Moves the store, or fails if the place is not there or fails a [check](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) |
> | 11 | `current` has no store | Names a place with a store or files of an earlier version | Takes it over | The same |
> | 12 | `current` has no store | Names a place that is not there, fails a check, or has a marker | Fails and names it. Nothing is created | The same |
> | 13 | `current` has no store | Names a place that is empty or does not exist, in a `<dir>` that is there | Makes it `current`, and deletes the marker of the old place and its directory | The same |
>
> A setting names a `takeover` also by its recorded path while the disk is away. The request then fails and the entry stays, because finishing it needs only the disk. It fails in the same way if something else is at that path by now: the marker of another place, files of somebody else, an empty directory or a symbolic link. Another disk can be mounted there, also one with the place of another host.
>
> If row 2 finds `current` at the path of a recorded `leftover` or `takeover`, two disks have changed places. That entry is dropped from the record with a warning, and nothing is deleted.
>
> While a store is open, because the Space is mounted or suspended, only rows 1, 3, 8 and 10 apply, and `MoveStore` is refused instead of moving. An attach that comes without a setting goes by rows 1, 3, 4 and 5. It finishes a recorded `takeover` before it creates a store, because the old store would be hidden otherwise, and fails if it cannot. Then it uses `current`.
>
> A setting that was removed names the default place, and is a difference like any other. A second `mount` of a mounted Space, which only renews the grant, goes on: `kleya` prints both places and how to move the store, and the store that is open stays in use. If it stopped, the grant would end and unmount the Space while programs use it. Every mount that opens a store stops, also that of a suspended Space. So `kleya` asks again, after `enroll-info` and right before `attach-grant`, whether the Space is still mounted, and exits `2` with nothing changed if it is not. If the Space is unmounted or its grant ends after that, the daemon refuses the request, because the key that it was sealed for is gone.
>
> **A chosen place** is a directory with mode `0700`. It holds `store/` and `place.json` ([`StorePlaceMarker`](../../spaces/specs/canonical-types.schema.json)) with a random `place_id`, which `store-location.json` has too. The marker stays when a clean unmount deletes the store. It is written as `place.json.tmp` and renamed. A directory with that file alone counts as empty, because a crash can leave it. So a place without a store is told apart from a disk that is not there, and from the place that another host has chosen on the same disk:
>
> | At `<dir>/<space>/` | Meaning |
> |---|---|
> | The marker with the right `place_id`, and a store | The store of this Space |
> | The marker with the right `place_id`, and no `store.json` | There is no store. The next attach creates one here |
> | Nothing, no marker, another marker, a symbolic link on the path, another owner or mode, or no answer within `STORE_PLACE_CHECK_TIMEOUT_SECONDS` | The place **is missing**. This includes a volume that is not mounted and whose mountpoint is an empty directory |
>
> **A missing place.** The daemon starts all the same, so that it can say what is wrong. As long as it has not opened the store, `use-store-dir`, `Status`, `AttachGrant` and a plain `Unmount` fail with `Validation`, and an `Unmount` with `force` or `offline` ends the daemon. Nothing is created at the place, at its mountpoint, at the default place or at another one that the setting names, and no `leftover` is deleted. Whoever asks whether the host has a store of the Space, such as `kleyad` after a restart, is told that it may have one. `Status` and `Unmount` also report the store at the default place that counts with the next attach (row 5). The place is looked at again with each request, so connecting the disk is enough.
>
> ```text
> the local store of space 'work' is at '/Volumes/usb/kleya/work', which is not there. It may have edits that are stored nowhere else. Nothing was changed. Connect the disk and repeat the command. If the disk has another path now, set `spaces.store_dir` or `spaces.work.store_dir` to the directory that has 'work' in it. If the store is lost, `kleya space unmount work --discard` gives it up
> ```
>
> If something else is at the path, or not as it was made, the message says "which is not there as it was made" with the reason. If nothing answers, it says so with the limit.
>
> The same holds if the setting names a `<dir>` that does not exist and there is no store yet: the mount stops, says which directory is not there, and creates no store anywhere.
>
> `unmount --discard` asks as usual, and the question says that the store at the missing place is given up and not deleted. If the disk has come or gone when the answer is given, the command exits `2` and changes nothing, because the answer was to another question. It then records `"default"`, and the next mount goes by the setting. If the setting still names the disk that is gone, that mount stops (row 12) until the line is changed. A store that an older Kleya has made at the default place counts from then on, and the command says so. If the `leftover` is there and has the whole store that a move was about to delete, that one becomes `current` again instead, and the command says so.
>
> **Two stores.** The daemon never chooses between two stores that both exist. It refuses an attach, a move and `unmount --discard` with both paths and changes neither:
>
> | Beside the store at `current`, there is one | How that comes about | What the message says |
> |---|---|---|
> | At the default place | An older Kleya, which does not know `store-location.json`, has made it, or somebody has copied it there | Set it aside with `mv '<state_dir>/work/store' '<state_dir>/work/store.other'`, mount, and unmount without `--offline`. Once that has deleted the store at `current`, run `mv '<state_dir>/work/store.other' '<state_dir>/work/store'` and `kleya space store move work` |
> | At the place that the setting names, without a marker | An earlier Kleya has made it with `XDG_STATE_HOME`, and a new store was begun before the setting named it | Set `spaces.work.store_dir` to the directory that has `current` in it, mount, and unmount without `--offline`. Once that has deleted the store at `current`, name the other directory again and mount |
> | At the place that the setting names, with the marker of `current` | Somebody has copied the place by hand instead of running `store move` | To go on with the store at `current`, change the line back. To go on with the copy, run `mv '<current>' '<current>.other'` and mount |
>
> An unmount keeps the store at `current` if something in it is stored nowhere else, for example a stash, and names it. That has to be stored or given up first. Until then the other store stays as it is, and nothing is lost.
>
> A default place that is the `leftover` is no exception from the first row, unless its database is byte for byte the one of `current`: an older Kleya may have used it after a move was cut short. The next mount goes on with a store that was set aside by the rules for a [retained one](../../spaces/specs/05-loopback-nfs-and-recovery.md#retained-local-store). Edits of a workspace that went on in the other store meanwhile go to quarantine.
>
> **Checks.** Whenever a place is used, the daemon checks what the table above says. When one becomes `current`, it also checks this, on a thread of its own and for at most `STORE_PLACE_CHECK_TIMEOUT_SECONDS`:
>
> | Check | Reason |
> |---|---|
> | `<dir>` is an existing directory. Symbolic links on its path are resolved once, and the result is recorded. It is valid UTF-8, has no control characters, and with `/<space>` at most `STORE_PATH_BYTES_MAX` long | Kleya creates only `<dir>/<space>/`. If it created `<dir>`, a mistyped volume would become a directory on the system disk |
> | `<dir>/<space>/` does not exist or is empty, except for a [disk under another path](../../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store) and for what an [earlier version](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version) has left | Whatever is there belongs to somebody else, also the place of another host on the same disk |
> | The file system is APFS on macOS, and ext4 or XFS on Linux | The store relies on `fsync`, atomic renames, modes and names that survive a power failure. FAT, exFAT, ext2, network file systems, FUSE, overlays and `tmpfs` lack one of these. The mount of a Space is NFS, so a place inside any mounted Space is refused by the same rule |
> | `<dir>` is not below `<state_dir>`, and not in a place that has a marker | It would collide with the directories of Spaces, or be deleted with the store of another one |
> | What an earlier version has left in `store/` without a `store.json` has only names that a store has | The next attach deletes such remains, and a directory of that name can have files of somebody else |
>
> The default place is not checked in this way, and goes on working on every file system on which it works today.
>
> An attach is refused if its mountpoint contains the place of the store or lies in it, because the mount would hide the store.
>
> **A place with a marker that this host has not recorded** belongs to another host, or this host has lost its state directory or has given the place up with `--discard`. It is refused. The message says that, and that whoever is sure that no other computer uses it can delete `place.json` there. What is left is then taken over like a store of an earlier version. If `current` has a store as well, they are two stores.
>
> **Who can choose.** A place is chosen over the control socket, which is open to the owner of the daemon and, on a Node, to its paired controllers through `kleyad`. Both can delete the store with `unmount --discard` already. No key and no grant is needed, and no content is shown. Whoever has stolen a grant can therefore do nothing here without the socket. A Node cannot send such a request to the machine of the owner, because `kleyad` takes them from its paired controllers only. A paired controller can have a Node make a directory `<dir>/<space>` where the user of its daemons may write, and nothing that is there already is overwritten. A `SpaceGrant`, a `SpaceConfig`, a peer and a file in the Space cannot name a place. A configuration that `KLEYA_CONFIG` names can, but it cannot make a store that exists move, because only `store move` does that, and both `store move` and a mount that makes a store print where it goes. A program that runs as the owner can do all of it, and it can delete or copy the encrypted files without Kleya as well.
>
> **Volumes that ignore owners.** macOS mounts volumes on external disks with `noowners` unless the user has changed that. Every user of the Mac then counts as the owner of every file, so mode `0700` protects nothing there. Such a volume is accepted, and `kleya` says what that means and how to change it, with `sudo diskutil enableOwnership <mountpoint>`:
>
> - Other users can copy, delete and replace the files. They cannot read content, and a changed record or extent fails its authentication.
> - They can put back an older copy of the whole store. Nothing in it shows that. A workspace whose lease has another epoch by now goes to quarantine. Under the same epoch, the host goes on from the older work.
> - They can put a symbolic link in the place of a directory. The daemon looks for links before it opens or deletes anything there, but not in the same moment.
> - They can put a directory with invented lease marks where a place is about to be chosen. A [takeover](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version) would add them to those of this host, which then refuses leases that are good until `kleya space recover` has settled it. They need the `SpaceId` for that. It loses no edit, and a place that is in use is not open to it, because marks are only read before a place counts.
>
> **What is not encrypted.** Contents, file names, attributes and symbolic links are. Whoever has the disk sees the names of the Space and of this directory, `store.json` with the `SpaceId`, the salt and `flushed`, how many inodes and extents there are and of what size, the object keys of commit attestations that wait, and the times of all these files. On a disk that is carried around, that is more visible than on a system disk.
>
> **A place that vanishes while the Space is mounted.** Reads and writes of the store fail with `NFS3ERR_IO`, the next sync fails, and the store [takes no more changes](../../spaces/specs/05-loopback-nfs-and-recovery.md#syncing-the-local-store). Chunks and extents are written only into directories that exist, so nothing is written to the disk below the mountpoint. A teardown looks for the marker before it deletes a store. If that is missing, the store counts as retained. The user connects the disk, ends the daemon with `kleya space unmount <name> --offline`, with `--force` if the mountpoint is busy, and mounts again. What was [synced](../../spaces/specs/05-loopback-nfs-and-recovery.md#syncing-the-local-store) is there.
>
> ### A store of an earlier version
>
> Earlier versions kept everything of a Space in `$XDG_STATE_HOME/kleya/spaces/<space>/` if that variable was set. No daemon reads the variable, and it moves nothing. That directory has the layout of a place without a marker, so a `store_dir` that names `$XDG_STATE_HOME/kleya/spaces` by its path makes it the place of the store. `use-store-dir` and a move take over a directory `<dir>/<space>/` that has no marker, belongs to the owner, and has nothing but `store/`, `lock`, `lease-marks.json` and `access.signed` in it, if there is no store at `current`. A `place.json.tmp` there does not count:
>
> 1. If `store.json` and the marks of the two directories do not all have the same `SpaceId`, it changes nothing and names both paths.
> 2. The daemon takes the `lock` there too, so that no older daemon uses the place, and holds it whenever it runs, for as long as that place counts. If an older daemon holds it, the request fails with `Validation`, asks for that daemon to be stopped, and changes nothing. The same holds for every later mount and for `unmount --discard`.
> 3. It records the place with a new `place_id` as `takeover`, and writes the marker.
> 4. It adds the lease marks to its own, the newer one for each lease and root. It copies `access.signed` if it has none. If it has another one, the copy is named `access.other`, and the next attach judges it [like a record that it reads](../../spaces/specs/03-sparse-storage-and-s3.md#access-record-and-key-generations), before it uses its own, and deletes it. If the two are in conflict, that attach first puts it under `access-held/`, where the owner's machines find it. One that cannot be used is deleted with a warning. While one waits, a takeover that brings a third record is refused with `Validation`. All of this is synced.
> 5. It deletes `lease-marks.json` and `access.signed` there. The state directory has both by now.
> 6. In one replacement of `store-location.json`, it makes the place `current` and removes `takeover`. A chosen place that was `current`, and had no store, becomes `leftover`.
>
> Every step can be repeated, and a crash before step 6 leaves `takeover` in the record. The next `use-store-dir` or move for that place, or an attach, then begins again with step 1. The daemon knows by `takeover` that the marker there is its own. From step 6 on, a file with marks at that place is never read, so nobody who can write to the disk can add some. Nothing of the store is copied, so this needs no room. The store works there already, so a file system that is not on the list is a warning and no refusal.
>
> **Files without a store.** A clean unmount by an earlier version leaves `lock`, `lease-marks.json` and `access.signed` in such a directory. If `current` has a store and the setting names the directory, `store move` first does steps 1, 2, 4 and 5 without a record, deletes the `lock`, and then takes the place for an empty one. A crash in between only means that this is repeated.

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Moving the local store (Add)

A new section after "Place of the local store":

> ## Moving the local store
>
> `MoveStore` takes the store from `current` to the place that the setting names. The daemon that holds the lock of the Space carries it out, and only while it has not opened the store. It needs no grant and no key, because it copies files that stay encrypted. The bucket is not used, and nothing has to be stored there first.
>
> **A mounted Space is not moved.** The request is refused with `Validation`, and the message gives the commands, which work as they are printed:
>
> ```text
> space 'work' is mounted. Its local store can be moved once it is unmounted. No edit is lost by that:
>   kleya space unmount work --offline
>   kleya space store move work
>   kleya space mount work --mountpoint '/Users/me/space/work' --lease-mode optimistic
> ```
>
> The last one has the mountpoint, the lease mode and, if the grant has one, the `--site` of the present mount. For a suspended Space it has the previous mountpoint and lease mode, and no `--site`. It needs no `--ws`: the store has the lease list, so the mount goes on with every workspace that the host held. Paths are quoted for a shell. On a Node the last line says instead to repeat the `kleya space attach` command on the controller, because only the owner's machine can sign a grant. That unmount already has a rule for everything that can be in the way:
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
> | 4. Copy every file of the store but `store.json`. Sync the files, then the directories up to and with `<dir>`. Read the files back from the disk and compare them with the `BLAKE3` digests that were computed while copying. Then copy, sync and compare `store.json` in the same way | The same. What has a `store.json` is a whole copy |
> | 5. In one replacement of `store-location.json`, make the new place `current` and the old one `leftover` | Either the old store counts or the new one. Both are whole and equal |
> | 6. Delete the old store, `store.json` first, then its marker, and its directory if that is empty. At the default place only `store/` is deleted | The new store counts. The next start or move goes on with the deletion |
> | 7. Remove `leftover` from the record | The same, with nothing left to delete |
>
> - **What is copied.** Every regular file below `store/` except the chunk cache, `reserve` and a database that is still being created. An orderly end has deleted the first two already, and no content is only in the cache. A symbolic link or special file fails the move. If the store was left by a crash, its database is copied as it is, and is repaired when it is next opened, as it would have been in the old place.
> - **An older daemon** knows another lock: `lock` in a place that was taken over from an earlier version. The move holds it from before step 1 until the old store is deleted, and is refused while somebody else has it. If the old place had none and has one before step 5, an older daemon has used the store meanwhile. The copy may be torn then, so it is deleted and the old store stays.
> - **On the same volume** the files are copied as well, and need room for a second copy until step 6.
> - **Without a store** at `current`, `use-store-dir` and `MoveStore` do the same steps without step 4 (row 13). If nothing is recorded yet, `"default"` is recorded first.
> - **When a `leftover` is deleted.** First, `current` must not be missing. Otherwise the old store may be the only one left, and it stays. Second, a chosen place needs its marker with the recorded `place_id`, or has to be empty. The default place has no marker, and one with a `store.json` is deleted only if its database is equal to that of `current`. Otherwise there are [two stores](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store). The same comparison protects a place that was taken over from an earlier version, which has a `lock`, because an older Kleya can have used that too. If it differs, it is not touched, and the entry is dropped with a warning that names it. If it is equal, the `lock` goes with it.
> - **When it cannot be deleted.** A chosen place that cannot be reached is a warning, stays recorded, and holds up neither a mount nor a move. A move that needs the entry for itself names the path of the forgotten one, which the user can delete. If a store at the default place cannot be deleted, the answer of the move names its `store/` and not the place, which has the lease marks and the record, and the daemon opens nothing and names the error, because it would soon be a second store. A chosen place that is there without its marker is not touched, and the entry is dropped with a warning that names it.
> - **Before a store is opened,** a daemon that finds a `leftover` writes `store-location.json` anew, by all steps of a replacement, so that a power failure cannot undo step 5 after new edits. To sync the old file again would not be enough, because a sync that has failed can report success the next time. It then deletes the `leftover`. All of this comes after the control socket is open, so that `Status` is answered. `use-store-dir` waits for it, and an `AttachGrant` meanwhile returns `Io` and can be repeated. If the replacement fails, the daemon opens nothing. If it fails in step 5 itself, the move ends with `Io` and neither store is deleted.
> - **A disk under another path.** If `current` is missing and the place that the setting names has its `place_id`, the disk or directory has only got another path. The daemon records the new path and copies nothing. A mount does this too, so changing the line is enough. A clone of the disk has the same `place_id`, and is then taken for the disk like a restored backup. If both are there and have a store, they are [two stores](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store).
> - **No room on the system disk** for the few hundred bytes of the record fails step 2 or 5. The old store counts, and no edit is touched.
>
> **Progress and interruption.** `kleya` reads the setting once and repeats `MoveStore` with that target. Each request is answered within `STORE_MOVE_ANSWER_SECONDS` with the state and the bytes done, also during step 1 (`checking`) and step 6 (`deleting`). A failure is the answer to the next request, and an end for which nobody asks within `STORE_MOVE_ABANDONED_SECONDS` is forgotten. A request with another target during a move is refused with `Io`. Two commands with the same target follow the same move. With `cancel` the daemon stops copying, deletes the new place and answers `cancelled`, or goes on to `done` if step 5 is over. If no request has been open for `STORE_MOVE_ABANDONED_SECONDS` before step 5, it cancels the move by itself, so a killed `kleya` leaves no copy behind. `use-store-dir`, `AttachGrant` and `Unmount` return `Io` during a move. A termination signal ends it like a crash, and whoever follows it gets `Io` with the advice to repeat the command. The daemon gives the move half a second to stop. One that only waits for its turn does nothing any more, and the daemon ends as usual. If a thread still works on the disk then, the daemon keeps the lock of the Space until its process has ended, so that no other one opens a store meanwhile.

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

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` → Assumptions and open questions, Decisions (Modify)

Current text:

> - *One local store per Space and host.* **Keep it at a fixed path instead of one directory for each run.** A daemon then finds what an earlier one has left without a search, and two stores with edits of the same workspace cannot exist.

Becomes:

> - *One local store per Space and host.* **Keep it at one recorded place instead of one directory for each run.** A daemon then finds what an earlier one has left without a search, and a second store is refused instead of used.
> - *Only the store moves.* **The lock, the marks and the record of the place stay where every program looks.** They are small. A lock on a disk that can be unplugged would not keep two daemons apart.
> - *A marker in the place.* **A random identifier in the place, and not its path alone.** `store.json` cannot serve, because a clean unmount deletes it. An empty directory of the right name could be made by hand or be the place of another host that uses the same disk under the same path, and two hosts would then share one store.
> - *One table for all cases.* **The setting, the record and the stores together have one result.** `use-store-dir`, `MoveStore` and an attach without a setting share it, so they cannot disagree.
> - *The daemon goes by the record.* **`kleya` passes the setting, and only `use-store-dir` and `MoveStore` compare it.** A daemon has no user whose configuration it could read: on a Node it is started by systemd, and a grant comes from another machine with a configuration of its own. The comparison is made under the lock, so two commands cannot both begin a store.
> - *Stop at a difference.* **Do not move the store as part of a mount.** A move can take long and needs room twice. A mount that is only told that the line has changed cannot know whether the user wants that now.
> - *Take over by name.* **A store of an earlier version is used once `store_dir` names its directory.** The daemon does not read `XDG_STATE_HOME`: a variable that is set in one shell and not in another is the failure to be ended.
> - *Copy, switch, delete.* **One atomic replacement decides which store counts.** Every other step can be repeated or undone without a look at the content.
> - *Copy also on the same volume.* **No hard links and no rename.** Hard links would let an older Kleya that opens the old store change the database of the new one. After a rename, the store would for a moment be in a place that does not count. A move within a volume is rare, because it frees no space.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> kleya space scratch <path|clean> <name>

Becomes:

> kleya space store move <name> [--json]
> kleya space scratch <path|clean> <name>

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on **`--discard`**:

> **The place of the local store.** `mount`, `store move` and `status` read `store_dir` from the [configuration](../../03-configuration.md#canonical-schema) and compare it with [where the store is](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store). `mount` does so before it asks for the root key. If the two differ and there is a store, `mount` exits `2`:
>
> ```text
> $ kleya space mount work
> the local store of space 'work' is not where the configuration says. Nothing was mounted or changed.
>   it is at:            '/Users/me/.config/kleya/spaces/work'
>   it should be at:     '/Volumes/usb/kleya/work' (spaces.store_dir in '/Users/me/.config/kleya/config.toml')
> to move it there:      kleya space store move work
> to leave it there:     set spaces.work.store_dir to '/Users/me/.config/kleya/spaces'
> ```
>
> The first way has `--config` with the file, unless it is the one that `kleya` finds by itself. If no line names a place, the message says `(no store_dir in '<file>')` or `(no configuration file)`. If the Space is attached without a mount or suspended, the message says so, and gives the commands to [unmount it first](../../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store). If it is mounted, `mount` only renews the grant: it says `The Space stays mounted with it, and only its grant is renewed.` in place of the second sentence, gives the same commands, and goes on. `unmount` compares nothing, so a Space can always be unmounted.
>
> **A new store.** If there was no store before the attach, `mount` says on stderr where it was made once the Space is mounted, with the volume, so that a mistyped path or a disk that is not connected is noticed. It asks nothing. The second line is printed only if no place was recorded for the Space on this host before:
>
> ```text
> made a new local store for space 'work' at '/Users/me/.config/kleya/spaces/work' (volume '/', apfs, 212 GiB free)
> if an earlier version of Kleya kept a store of it on this host with XDG_STATE_HOME set, that one is still there. To use it, unmount the Space without --offline, set spaces.work.store_dir to '<XDG_STATE_HOME>/kleya/spaces', and mount again
> ```
>
> The place in the first line is the `store_dir` that `Status` has after the attach. If two commands with different settings mount a Space without a store at the same moment, one store is made, at the place that the later comparison has recorded. The command whose setting names another place says so in a warning, and leaves the volume out of its first line.
>
> **`XDG_STATE_HOME`.** `kleya` looks below it for one purpose, before `mount`, `store move`, `gc` and `recover` start a program for the Space. It does not look on a Node, whose daemons never went by it. If there is no store at the recorded place, and `$XDG_STATE_HOME/kleya/spaces/<name>/` has a store or lease marks and is not the place that the setting names, the command exits `2`, changes nothing and gives the line that is missing:
>
> ```text
> an earlier version of Kleya has kept data of space 'work' in '/Volumes/usb/state/kleya/spaces/work', because XDG_STATE_HOME is set. Kleya no longer goes by that variable. To use it, set spaces.store_dir to '/Volumes/usb/state/kleya/spaces' in '/Users/me/.config/kleya/config.toml' and repeat the command
> ```
>
> It names `spaces.<name>.store_dir` instead if `spaces.store_dir` is set to something else already. It also exits `2` if the variable names a directory that does not exist, no `store_dir` is set and nothing is recorded, because the disk may not be connected. The message says that, names the directory, and gives the command that goes on without the variable, for example `env -u XDG_STATE_HOME kleya space mount work`. If there is a store at the recorded place and another one below the variable, the command names the latter in a warning and goes on, unless the setting names it (row 9).
>
> `gc` and `recover` need the lease marks and start no daemon that takes them over. So they also exit `2` while there is a `lease-marks.json` at the place that the setting names, with or without the variable, and name `kleya space store move work` as the command to run first. That takes the place over without a mount.
>
> **`store move`** moves the local store of the Space on this host to the place that the configuration names, with every edit in it ([Moving the local store](../../spaces/specs/05-loopback-nfs-and-recovery.md#moving-the-local-store)). It takes no path. The Space must not be mounted. `kleya` starts the daemon if none runs, and leaves it running for the next mount. The command asks nothing, because nothing can be lost: the old store is deleted only once the new one is complete, compared and in use.
>
> ```text
> $ kleya space unmount work --offline
> $ kleya space store move work
> copying 12.4 GiB from '/Users/me/.config/kleya/spaces/work' to '/Volumes/usb/kleya/work' (volume '/Volumes/usb', apfs, 1.6 TiB free)
> this volume ignores owners: other users of this computer can delete or replace the files there, but not read their content; `sudo diskutil enableOwnership '/Volumes/usb'` changes that
> copied 3.1 of 12.4 GiB
> comparing the copy
> the local store of space 'work' is at '/Volumes/usb/kleya/work'
> $ kleya space mount work
> ```
>
> The last line of the move goes to stdout and everything else to stderr, with a line of progress every `STORE_MOVE_PROGRESS_SECONDS`, also while it compares (`compared 3.1 of 12.4 GiB`), checks (`looking at both places`) and deletes (`deleting what does not count any more`). A move that is over within the first answer prints only the last line and any remark on the volume. If the store is where the configuration says, only the last line is printed. Without a store the command records the place and prints `space 'work' has no local store on this host; the next mount makes it at '/Volumes/usb/kleya/work'`. `--json` emits `JsonData` with `space_name`, `store_dir`, `copied_bytes` (`0` if nothing was copied) and `leftover`, which is the path of an old store that could not be deleted, or `null`.
>
> | Outcome | Exit |
> |---|---|
> | The store is at the new place, or was there already. An old store that could not be deleted is a warning | `0` |
> | The Space is mounted or suspended and the setting names another place, the present place is missing, there are two stores, or the new place fails a check. Nothing has changed | `2` |
> | A workstation has neither a configuration nor a state directory for the Space | `3` |
> | Copying or comparing failed, there is too little room, or another move is under way. The old store counts | `74` |
> | The record was replaced but could not be synced. Both stores are kept, and the message names both. Repeating the command settles it | `74` |
> | Interrupted. The old store counts and the copy is deleted. If the new one counted already, the command finishes with `0` | `130` |
>
> Repeating the command after any of these is safe. After an interruption the copy begins again.
>
> `kleya space status` shows the place as `store_dir=`, and `--json` as `store_dir`. If the configuration names another one, it also shows `configured_store_dir=`, and stderr has the command that moves the store. `--json` always has `configured_store_dir`. If the place is missing, the command fails with the [message](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) that says so, with or without a running daemon.
>
> **On a Node** nothing creates a `config.toml`. `RemoteMachine` cannot write one, because it refuses files in `.config/kleya/`, and the setting of the controller is not sent, because it names a disk of another machine. To use an instance volume, for example:
>
> 1. In `kleya connect` or `kleya node exec`, create a directory on the volume that belongs to the user of the daemons, and write `store_dir` into `~/.config/kleya/config.toml` of that user.
> 2. Run `kleya space store move <name>` there, also if the Space was never attached on that Node. That records the place in `/var/lib/kleya/spaces/<name>/store-location.json`, where the units and `kleyad` find it. If the Space is attached, run `kleya space unmount <name> --offline` first.
> 3. Attach the Space from the controller, again if it was attached before, because an unmount takes the grant away.
>
> `kleya space attach --node` and `kleya launch --space` go by the record of the Node. If its configuration was changed and nothing was moved, they go on with the store that counts, and only `kleya space status` on the Node shows the difference. What is on an instance volume is lost when the instance is stopped, with every edit that is not in the bucket. The place is then missing, and `kleya space unmount <name> --discard` on the Node gives it up.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Daemon lifecycle and unmounted worker mode (Modify)

Current text:

> (`<state_dir>` is `$XDG_STATE_HOME/kleya/spaces` or `~/.config/kleya/spaces`, `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`)

Becomes:

> (`<state_dir>` is `~/.config/kleya/spaces`, and without `HOME` an error; `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`, which is for tests; the [place of the store](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) is recorded in it)

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Assumptions and open questions, Decisions (Add)

> - *A command for the move, without a path.* **`store move` goes to the place that the configuration names.** A path on the command line would be a second place to say the same, and the next mount would stop because the two differ.
> - *Say it, do not ask.* **`mount` prints where a new store is made.** A question before every first mount would hold up scripts and everybody who never moves a store. What it would protect is an old store below `XDG_STATE_HOME`, which stays whole and can be [taken over](../../spaces/specs/05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version) later.
> - *Unmount by hand.* **`store move` refuses a mounted Space instead of unmounting it.** The mount needs the root key and the options of the user again, and a command that fails between the two would leave a Space unmounted that nobody wanted to unmount.
> - *Leave the daemon running.* **`store move` does not end the daemon that it has started.** Another `kleya space mount` may use it by then, and ending it would unmount that.

### `.specs/spaces/specs/01-domain-model.md` → Entities (Add)

After `LocalStoreRecord`:

> - **`StoreLocation`** — plaintext `0600` file `<state_dir>/<space>/store-location.json` that says where the [local store](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) lies: `version` (`1`), `current`, and optionally `leftover` and `takeover`. Each place is a `StorePlace`, and no two are the same.
> - **`StorePlace`** — `"default"`, or the absolute `path` of `<dir>/<space>` without symbolic links and its `place_id`.
> - **`StorePlaceMarker`** — plaintext `0600` file `place.json` in a chosen place, holding `version` (`1`) and the random `place_id`.

### `.specs/spaces/specs/01-domain-model.md` → Identifiers and named limits (Add)

After `STORE_SYNC_THREADS`:

> | `STORE_PATH_BYTES_MAX` | `1_024` | Longest path of a chosen place, with the name of the Space |
> | `STORE_LOCATION_BYTES_MAX` | `32_768` | Largest `store-location.json` or `place.json` a host will read (32 KiB) |
> | `STORE_PLACE_CHECK_TIMEOUT_SECONDS` | `5` | Limit on looking at a chosen place, whose volume may not answer |
> | `STORE_COPY_BUFFER_BYTES` | `1_048_576` | Read at once when a store is copied or compared (1 MiB) |
> | `STORE_MOVE_ANSWER_SECONDS` | `1` | Longest wait for an answer to `MoveStore` |
> | `STORE_MOVE_PROGRESS_SECONDS` | `5` | Time between two lines of progress |
> | `STORE_MOVE_ABANDONED_SECONDS` | `10` | Time without an open request after which a move is cancelled |

### `.specs/core/specs/04-supervision-and-updates.md` → Rights to control units (Modify)

In the entry **Spaces with a local store**, current text:

> it looks for `/var/lib/kleya/spaces/<space>/store/` and starts the unit of each such Space that does not run.

Becomes:

> it looks in `/var/lib/kleya/spaces/<space>/` for a local store, or for the record of the chosen [place](../../spaces/specs/05-loopback-nfs-and-recovery.md#place-of-the-local-store) of one, and starts the unit of each such Space that does not run. A place that is missing counts as a store, because it may have one.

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

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> So does a local store that cannot be used, for example because it is damaged or belongs to another Space; the message names its path.

Becomes:

> So does a local store that cannot be used, for example because it is damaged or belongs to another Space; the message names its path. The same holds if the store is not where the configuration says, if its place is missing, if there are two stores, if a place is not suitable, and if `kleya space store move` finds the Space mounted. A move that fails while it copies, compares or records returns `Io` (74).

### `.specs/08-testing.md` → Regression coverage (Add)

> - Verify the place of a local store: a setting that differs from the record stops a mount with both places and changes nothing, also if the line was removed; a missing place, an empty mountpoint and a foreign marker are refused by every command, and nothing is created anywhere; every program finds the same store with and without `XDG_STATE_HOME` and with any configuration; a store of an earlier version is taken over once the setting names it; two stores are refused with both paths, and the steps in the message end with the edits of both. Verify the move: after a crash at each step, a full disk and a damaged copy, exactly one whole store counts, every edit that is not in the bucket is in it, and the repeated command completes; no old store is deleted while the new place is missing, or after an older version has used it.

---

## Type changes

For the global [`canonical-types.schema.json`](../../canonical-types.schema.json):

```json
{
  "$comment": "Folds into the global canonical-types.schema.json on merge. New: SpacesCfg, SpaceStoreCfg, StoreDirSetting. Config gets the property shown here beside those that it has.",
  "$defs": {
    "StoreDirSetting": {
      "description": "Directory that has a directory for each Space. Absolute, or beginning with ~/. Without control characters.",
      "anyOf": [
        { "type": "null" },
        { "type": "string", "pattern": "^(/|~/)[^\\u0000-\\u001f\\u007f]*$" }
      ],
      "default": null
    },
    "SpaceStoreCfg": {
      "description": "Settings of this host for one Space.",
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "store_dir": { "$ref": "#/$defs/StoreDirSetting" }
      }
    },
    "SpacesCfg": {
      "description": "Settings of this host for Spaces. Every property has an underscore, which the name of a Space cannot have.",
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "store_dir": { "$ref": "#/$defs/StoreDirSetting" }
      },
      "patternProperties": {
        "^[a-z0-9][a-z0-9-]{0,62}$": { "$ref": "#/$defs/SpaceStoreCfg" }
      }
    },
    "Config": {
      "properties": {
        "spaces": { "$ref": "#/$defs/SpacesCfg", "default": {} }
      }
    }
  }
}
```

For the [`canonical-types.schema.json`](../../spaces/specs/canonical-types.schema.json) of Spaces:

```json
{
  "$comment": "Folds into the spaces canonical-types.schema.json on merge. New: StorePlace, StoreLocation, StorePlaceMarker, StoreVolume. SpaceIpcRequest and SpaceIpcResponse get the variants below in their oneOf. The variant 'status' of SpaceIpcResponse gets the optional property store_dir, a string with minLength 1, which a daemon of an earlier version does not send.",
  "$defs": {
    "StorePlace": {
      "description": "A place for the local store of one Space: the default one, or one that the user has chosen.",
      "oneOf": [
        { "const": "default" },
        {
          "type": "object",
          "required": ["path", "place_id"],
          "additionalProperties": false,
          "properties": {
            "path": {
              "type": "string",
              "pattern": "^/[^\\u0000-\\u001f\\u007f]*$",
              "maxLength": 1024,
              "description": "Absolute path of <dir>/<space> in UTF-8, without symbolic links. At most 1024 bytes."
            },
            "place_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        }
      ]
    },
    "StoreLocation": {
      "description": "Plaintext store-location.json in the state directory of a Space.",
      "type": "object",
      "required": ["version", "current"],
      "additionalProperties": false,
      "properties": {
        "version": { "const": 1 },
        "current": { "$ref": "#/$defs/StorePlace" },
        "leftover": {
          "$ref": "#/$defs/StorePlace",
          "description": "A place where nothing counts and that is to be deleted. Absent if there is none."
        },
        "takeover": {
          "$ref": "#/$defs/StorePlace",
          "description": "A place of an earlier version that is being taken over. It is never deleted. Absent if there is none."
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
    "StoreVolume": {
      "type": "object",
      "description": "The volume on which a place lies.",
      "required": ["mountpoint", "file_system", "available_bytes", "ignores_owners"],
      "additionalProperties": false,
      "properties": {
        "mountpoint": { "type": "string", "minLength": 1 },
        "file_system": { "type": "string", "minLength": 1 },
        "available_bytes": { "type": "integer", "minimum": 0 },
        "ignores_owners": { "type": "boolean" }
      }
    },
    "SpaceIpcRequest": {
      "oneOf": [
        {
          "type": "object",
          "description": "Compare the setting with the record, and use the place that it names if no store has to be moved for that.",
          "required": ["ipc_version", "kind", "dir"],
          "additionalProperties": false,
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "use-store-dir" },
            "dir": {
              "type": ["string", "null"],
              "pattern": "^/[^\\u0000-\\u001f\\u007f]*$",
              "maxLength": 1024,
              "description": "store_dir of the configuration for this Space, with ~/ expanded. null without a setting, which means the default place."
            }
          }
        },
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
              "pattern": "^/[^\\u0000-\\u001f\\u007f]*$",
              "maxLength": 1024,
              "description": "store_dir of the configuration for this Space, with ~/ expanded. null without a setting, which means the default place."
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
          "description": "Answer to use-store-dir. Places are paths of <dir>/<space>.",
          "required": ["kind", "state", "store_dir", "configured_store_dir", "has_store", "was_recorded", "taken_over"],
          "additionalProperties": false,
          "properties": {
            "kind": { "const": "store-place" },
            "state": {
              "enum": ["ready", "differs"]
            },
            "store_dir": { "type": "string", "minLength": 1, "description": "The place that counts now." },
            "configured_store_dir": {
              "type": "string",
              "minLength": 1,
              "description": "The place that the setting names. The same as store_dir if the state is ready."
            },
            "has_store": { "type": "boolean", "description": "Whether there is a store. If not, the next attach makes one." },
            "was_recorded": { "type": "boolean", "description": "Whether this host had a record or a store before the request." },
            "taken_over": { "type": "boolean", "description": "Whether this request took over what an earlier version has left." },
            "volume": { "$ref": "#/$defs/StoreVolume", "description": "The volume of store_dir. Absent if the state is differs." }
          }
        },
        {
          "type": "object",
          "description": "Answer to move-store.",
          "required": ["kind", "state", "store_dir", "done_bytes", "total_bytes"],
          "additionalProperties": false,
          "properties": {
            "kind": { "const": "store-move" },
            "state": {
              "enum": ["checking", "copying", "comparing", "deleting", "done", "cancelled"]
            },
            "store_dir": { "type": "string", "minLength": 1, "description": "The place that counts now." },
            "done_bytes": { "type": "integer", "minimum": 0 },
            "total_bytes": { "type": "integer", "minimum": 0 },
            "volume": { "$ref": "#/$defs/StoreVolume", "description": "The volume of the new place. Absent until it is checked." },
            "leftover": { "type": "string", "minLength": 1, "description": "Path of an old store that could not be deleted." }
          }
        }
      ]
    }
  }
}
```

A random `place_id` has the form of a `Blake3Digest`, 64 hexadecimal characters, and is not a digest of anything. `store_dir` in a message of `kleya`, in `status` and in these types is the place `<dir>/<space>`, also for the default place.

---

## Implementation notes

Two pull requests for one release. The first alone can stop a mount and not offer the move, so it is not released without the second.

### 1. The setting and the record

- `crates/kleya-core/src/config.rs`: `SpacesCfg` with `store_dir` and a `BTreeMap` of `SpaceStoreCfg`. `serde(flatten)` cannot be combined with `deny_unknown_fields`, so it gets a visitor like `unique_provider_map`, which refuses unknown and duplicate keys, and a `Serialize` that writes `store_dir` before the tables. A throwaway program with this form read all four formats and wrote TOML that it read back as the same value; it is not in the repository. YAML takes `null` as a name only in quotes. `kleya-core` does not know `SpaceName`, so it checks the pattern itself, and a test in `kleya-cli` compares the two. The names of the settings are a constant list, and a test checks that each has an underscore. `[spaces]` is left out of `config show` if it is empty.
- `crates/kleya-core/src/parsed_config.rs`: `store_dir_of(space)` returns the setting for a Space with `~/` expanded, and which of the two keys it comes from. `config_loader.rs` hands on the path of the file that it has read, for the messages. Its errors for a wrong key stay as general as they are.
- `crates/kleya-ipc/src/paths.rs`: `spaces_state_dir` loses `XDG_STATE_HOME`, and returns an error without `HOME` instead of `/tmp/kleya-spaces`, which would be a second place for a store. A new `store_place(state_dir, space)` reads `store-location.json`, checks the place and returns the directory of the store, that nothing is recorded, or why the place cannot be used. `has_local_store` and `spaces_with_local_store` call it, and answer `true` for a missing place, for a record that cannot be read or has a `takeover`, and for a store at the default place that is not `current`. A look can take `STORE_PLACE_CHECK_TIMEOUT_SECONDS` for each Space, so `kleyad` does it on a blocking thread and starts the units of the others meanwhile. `kleyad` (`supervision/spaces.rs`), `kleya` and `kleya-spaced` all come here, so none has rules of its own. The comparison of a setting with the record is a function here too, which `use-store-dir`, the move and `status` share. `StoreLocation` and `StorePlaceMarker` live in this crate, because `kleyad` does not use `space-core`.
- `crates/space-daemon/src/local_store.rs`: `StoreDir` asks `store_place` instead of `LocalStoreRecord::store_dir`, before `open`, `record`, `has_store` and `delete`. `delete` treats "not found" as success today, so without the look for the marker a vanished volume would count as a deleted store. `prepare` calls `ensure_private_dir`, which creates every missing directory above the store, and `EncryptedLocalStore` uses `create_dir_all` in `create` and `with_database`. At a chosen place each of them may create only `store/` and what is below it.
- `crates/space-nfs/src/volume.rs`: `measure_volume_of` keeps the directory open and uses `fstatvfs`.
- `crates/space-daemon/src/service/`: `use-store-dir`, with the `attaching` lock held, the table of combinations as one function with a test for each row, and the takeover of a store of an earlier version. The marks can be merged without a key, because `lease-marks.json` is plaintext with `space_id` and hashed names. `kleya-spaced worker` needs no change: it reads the marks in the state directory, and `kleya` does not start it while there are marks below `XDG_STATE_HOME`, or at the place that the setting names, which have not been taken over.
- `crates/kleya-cli/src/space.rs`: `mount_local_space` starts the daemon if none runs and sends `use-store-dir` before `Owner::open`, which can ask for the root key. The look below `XDG_STATE_HOME` comes before a daemon or worker is started. `attach_space` for a Node sends nothing new. `space_unmount/mod.rs` in the tests sets the variable and needs `HOME` instead.
- **An older daemon** that still runs answers `use-store-dir` with `invalid`. A place that cannot be used has the same code, so `kleya` recognizes the older daemon by how its text begins, `invalid SpaceIpcRequest JSON: unknown variant`, which no released version can change any more. If its `Status` shows that it has a store open or retained, that store counts, and `kleya` goes on with the mount and says that the setting takes effect after an unmount. Otherwise the daemon would begin a store without looking at the setting, so `kleya` exits `2` and asks for `kleya space daemon stop <name>`.
- **An older `kleya`** refuses a configuration that has `[spaces]`, like any unknown key. Whoever goes back to an earlier version has to move the stores to the default place and take the table out first.
- **The file system,** without `unsafe`:

  | System | File system | Mountpoint and owners |
  |---|---|---|
  | macOS | `f_fstypename` is `apfs` | `f_mntonname`, both from `rustix::fs::fstatfs` (feature `fs`), and `MNT_IGNORE_OWNERSHIP` from `nix::mount::MntFlags` (feature `mount`) |
  | Linux | The type field in the line of `/proc/self/mountinfo` whose mount ID is the `mnt_id` in `/proc/self/fdinfo/<fd>` of the open directory. `statfs` cannot serve, because ext2, ext3 and ext4 have the same number | The mountpoint field of that line. Octal escapes such as `\040` are decoded |

  A new dependency feature is needed in `kleya-ipc` or `space-daemon`, and no new crate.
- `unmount --discard` for a missing place, the check of the mountpoint in `service/attach.rs`, `store_dir` in `status`, and the documentation. The help texts of `init` and `mount` name the setting.

### 2. The move

- The steps are in a new `crates/space-daemon/src/local_store/transfer.rs`, because they share the record and the markers with the table of combinations. They run with `SpaceState::Detached` only, on a blocking thread, with the `attaching` and `teardown` locks held. A new `crates/space-daemon/src/store_move.rs` answers the requests: it begins a move, follows it, and ends one for which nobody asks. Each step that changes a disk is followed by `crash_point()`, as in `local_store.rs`.
- A new `crates/space-nfs/src/storage/copy.rs` copies and compares, beside the code that syncs the store, and `STORE_COPY_BUFFER_BYTES` is in the limits of that crate. The limits that `kleya` shares with the daemon are in `space-core`. Extents are copied by `STORE_SYNC_THREADS` threads. Before the comparison, Linux drops the pages of the copy from memory as `forget_cached` in `storage/disk.rs` does. macOS uses `rustix::fs::fcntl_nocache` when it writes the copy and when it reads it: with `F_NOCACHE` on the reader alone, pages that are still in memory are [used all the same](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/vfs/vfs_cluster.c) (`cluster_read_direct`). The database of the source is read past the cache too, for the reason given at `forget_cached`.
- The commands for a mounted Space are made by the daemon, which knows the mountpoint, the lease mode and the site of the grant. Every path is put in single quotes, with `'\''` for a quote in it. The daemon does not know `--config`. If the command needs it, `kleya` adds that each of the commands needs it too.
- On a Node, systemd starts the daemon again five seconds after an `unmount --offline`. `kleya` therefore waits for that one if the Space has a store or a place, and starts one itself only if none answers within 10 s, twice the pause of systemd. That one registers with `kleyad`, which uses it for the next attach. systemd does not start it again if it crashes, but `kleyad` starts the unit when it starts next.
- A daemon that was started before the update does not know `move-store` and answers with an error. `kleya` then asks for `kleya space daemon stop <name>`.

### For the update

Existing stores at the default place need nothing. `CHANGELOG.md` gets this, marked as a breaking change:

> `XDG_STATE_HOME` no longer moves the local store of a Space. `store_dir` under `[spaces]` in `config.toml` does. If you have set the variable for `kleya`, also in a shell function or alias:
>
> 1. Before the update, run `kleya space unmount <name> --offline` for each Space, with the variable set as usual.
> 2. After the update and **before the first mount**, add these lines to `~/.config/kleya/config.toml`, with the value of the variable in place of `/Volumes/usb/state`:
>
>    ```toml
>    [spaces]
>    store_dir = "/Volumes/usb/state/kleya/spaces"
>    ```
>
> 3. Run `kleya space mount <name>`. It goes on with the store where it is, and `kleya` no longer needs the variable. To move the store elsewhere, change the line and run `kleya space store move <name>`.
>
> If you mount without the line, and `kleya` sees the variable, it stops and shows the line. If it does not see the variable, it makes a new store and prints where. Your old store is not touched. To use it, unmount the Space without `--offline`, add the line, and mount again.

Three things keep the empty store from hiding the old one: this step, the stop where `kleya` sees the variable, and the lines printed about a new store. The case that is left is a user who has not read the first, runs `kleya` from a shell without the function, and overlooks the last. That user works in a new store until they notice. No edit in the old one is lost: once it is taken over, a workspace that went on meanwhile goes to quarantine by the usual rules. Its lease marks do not protect until then either.

### Tests

Crash tests kill a child process at each `crash_point`, like `at_every_step` in `local_store/tests.rs`. After each one a store with an unflushed edit is opened at the place that counts, the edit is read, and the move is repeated until it completes.

| Test | Checks |
|---|---|
| `spaces_settings_read_the_same_in_every_format` | TOML, YAML, JSON and JSONC, tables in either order, `config show` read back. Refused: an unknown and a duplicate key, a string for a Space, `[spaces.store_dir]`, a name of 64 characters, a relative path, `~`, an empty one, one with NUL. Accepted: a name of 63 characters, one of digits, a Space that does not exist |
| `the_setting_of_a_space_comes_first` | Both keys, one, none, and the same directory in the other key without a difference |
| `a_difference_stops_a_mount` | A changed line, a removed one, another file by `--config` and `KLEYA_CONFIG`, a mounted Space: exit `2`, both places, the file and the command in the message, and an unchanged listing of both disks. The two ways in the message work as printed, with a quote and a space in the path |
| `a_difference_without_a_store_moves_nothing` | `mount` and `store move` with no store at `current`: the new place is recorded, and the old marker is deleted |
| `a_setting_is_compared_by_its_directory` | A symbolic link, a trailing slash, `~/`, the path of the state directory, and another case of the path on macOS. With the disk away, the same text and another one both give the message for a missing place |
| `every_combination_has_one_result` | Each row of the table, for `use-store-dir` and for `MoveStore`, with the Space closed, mounted and suspended, and for an attach without a setting: the answer, the record and a listing of both disks |
| `two_commands_with_two_settings_make_one_store` | Both mount at the same moment without a store. Each prints the place where the store is, and the one that wanted another place warns |
| `a_new_store_is_named` | On stderr, with the volume, only when one was made. The second line only without an earlier record |
| `a_daemon_without_kleya_goes_by_the_record` | Started by hand and by the unit, and an attach from a controller: the recorded place, and the default one without a record, also with another setting in the home directory |
| `a_crash_before_the_target_is_recorded_changes_nothing` | Step 1 |
| `a_crash_after_the_target_is_recorded_leaves_the_old_store` | Step 2, before the directory exists |
| `a_crash_while_the_place_is_made_leaves_a_leftover_that_is_deleted` | Step 3: with an empty directory, with `place.json.tmp` alone, and with the marker |
| `a_crash_while_files_are_copied_leaves_the_old_store` | Step 4: at each file, after `store.json`, before and after each comparison, to a chosen place and to the default one |
| `a_crash_at_the_switch_leaves_one_store_that_counts` | Step 5: before and after the rename |
| `a_crash_while_the_old_store_is_deleted_leaves_the_new_one` | Steps 6 and 7: after `store.json`, halfway, and before the record is cleared |
| `an_old_store_stays_while_the_new_place_is_missing` | A crash after step 5, then a start without the new volume: the old store is whole. `unmount --discard` then makes it count again, at the default place and at a chosen one |
| `an_old_store_that_was_used_again_is_not_deleted` | A crash after step 4 of a move to the default place, and after step 5 of one from it. Then a store edit at the default place without `store-location.json`, as an older version makes it: two stores, and both edits are there |
| `a_switch_that_cannot_be_synced_deletes_nothing` | Step 5 with a failing sync, and an open that replaces the record first, or opens nothing |
| `a_full_disk_at_any_step_keeps_the_old_store` | Both disks full in turn. Room for one byte less than needed, exactly enough, and one more |
| `a_damaged_copy_is_noticed` | One byte changed in the database, in an extent and in `store.json` before the comparison |
| `an_interrupted_move_leaves_no_copy` | `cancel` in each state, and no request for `STORE_MOVE_ABANDONED_SECONDS` less one second, exactly that, and one more |
| `two_commands_do_not_make_two_moves` | The same target twice, another target, `AttachGrant` and `Unmount` during a move, and a mount right after it |
| `a_missing_place_is_never_replaced` | No directory, an empty one, another marker, a symbolic link, mode `0750`, and no answer for `STORE_PLACE_CHECK_TIMEOUT_SECONDS` less one second, exactly that, and one more, each with the same setting, another and none: `mount`, `status`, `unmount` and `store move` exit `2`, and a listing of both disks is unchanged. `unmount --force` and `--offline` end the daemon. The same without a store, with a `<dir>` that does not exist |
| `a_disk_under_another_path_is_found` | With the line changed, `mount` and `store move` change only the record. With both paths present it is refused |
| `two_stores_are_refused` | Each row of the table. The steps in the message are run as printed and end with the edits of both. With one store, at the default place, that one counts, and the place that counted before is deleted and can be chosen again. A stash in the store at `current` keeps both |
| `the_commands_for_a_mounted_space_work_as_printed` | A mountpoint and a target with a space and a quote, `strict`, a site, two held workspaces with edits. After the three commands, the mount has the same options and workspaces, and the edits |
| `a_place_is_chosen_before_the_first_mount` | The setting alone on a workstation, and one `store move` on a Node. The first store is created there, and nothing at the default place |
| `a_volume_that_vanishes_keeps_its_edits` | On Linux with a loop device and `dmsetup`, as root and `#[ignore]`: nothing is written below the mountpoint, and synced edits are there afterwards |
| `the_state_directory_does_not_follow_the_environment` | `kleya`, `kleyad`, `kleya-spaced` and its worker with and without `XDG_STATE_HOME`. Without `HOME`: an error, and nothing below `/tmp` |
| `a_store_of_an_earlier_version_is_taken_over` | Named by the setting: with a crash at each step, older and newer marks, another `access.signed`, another `SpaceId`, a store at `current`, only marks, only marks while `current` has a store that is then moved there, marks that are put there after the takeover, an attach without a setting after a crash, a setting that has changed since the crash, another file in the directory, a running older daemon, an older daemon that starts afterwards, and a full disk with room for the record alone |
| `a_store_below_xdg_state_home_is_not_overlooked` | Without the setting: `mount`, `store move`, `gc` and `recover` exit `2` with the line, start no program. With the line, `mount` and `store move` work, and `gc` and `recover` name `store move` until the place is taken over, also without the variable. A variable that names no directory. With a store at the recorded place it is a warning. Without the variable a new store is made and named, and the steps in the changelog then end with the old edits |
| `a_difference_does_not_stop_a_mount_that_only_renews_a_grant` | The grant is renewed and both places are named. The mount after an unmount stops |
| `a_renewal_opens_no_store_if_the_space_was_unmounted_meanwhile` | Unmounted between the question and the attach, with and without `--offline`: exit `2`, and nothing is changed |
| `an_older_daemon_is_not_given_a_first_store` | One without a store: exit `2`. One with a mounted Space: the grant is renewed |
| `an_unsuitable_place_is_refused` | `tmpfs`, ext2, an NFS mount, a directory below the state directory, a marker that is not recorded, a path of 1,023, 1,024 and 1,025 bytes, one that is not UTF-8, a file, a directory with content, a mountpoint around the place |
| `a_record_of_the_wrong_size_or_version_is_refused` | 32,767, 32,768 and 32,769 bytes, `version` `2`, an unknown field, two equal places. Three of the longest paths fit |
| `a_copy_is_whole_at_the_edges_of_the_buffer` | Files of `STORE_COPY_BUFFER_BYTES` less one byte, exactly that, one more, and empty ones |
| `a_move_answers_in_time` | A disk that is slow in each state: every answer comes within `STORE_MOVE_ANSWER_SECONDS`, and a line of progress after `STORE_MOVE_PROGRESS_SECONDS` and not before |

By hand on a Mac, with the results in the pull request: a USB volume with `noowners` that is unplugged while the Space is mounted, a move of a store of at least 10 GiB to it and back, and the update of a Space whose store is below `XDG_STATE_HOME`, by the steps of the changelog and without them, with the variable and without.

### Other change specs

| Change spec | Overlap |
|---|---|
| [`macos_mount_files`](../2026-12-26-macos_mount_files.md) | Covers `._*` files. APFS stores attributes itself, so macOS writes none into a place |
| [`node_agents`](../2026-12-26-node_agents.md) | Adds `required_presets` to `Config` and changes the same sentence of `03-configuration.md`; the later one keeps both names. It refuses its own key in a file that `--config` names, because a repository can bring one. `[spaces]` is allowed there, since it can move no store |
| [`space_without_mount`](../2026-12-26-space_without_mount.md) | `copy.json` stays in `<state_dir>/<space>/` and the plaintext copy stays where it is. The commands for a mounted Space need its option for the form. A missing place is not "a `copy.json` without a store". The copy and the store can then be on two volumes, and each has to be measured |
| [`spaces_cache`](../2026-12-26-spaces_cache.md) | Its directories are below `XDG_CACHE_HOME`, are no part of the store and do not move |
| [`space_repository`](../2026-12-26-space_repository.md) | Changes the same lists of commands |
| [`space_command_output`](../2026-12-26-space_command_output.md) | Its `profile` is in `SpaceConfig`, which goes to other hosts. A path of this host does not belong there |

---

## Merge plan

1. After both pull requests, apply the blocks above, and set the `**Date:**` of each page.
2. Add `SpacesCfg`, `SpaceStoreCfg`, `StoreDirSetting` and `spaces` in `Config` to the global [`canonical-types.schema.json`](../../canonical-types.schema.json). Add the four types, the four variants and `store_dir` to that of [Spaces](../../spaces/specs/canonical-types.schema.json).
3. Set the status here to `Merged` with the date, move the file to `merged/`, correct its links, and move its entry in [`README.md`](../../README.md).

An older `kleya-spaced` does not know `store-location.json` and begins a store at the default place. The next newer one refuses that as two stores.

---

## Assumptions and open questions

**Assumptions**

- `kleya` and `kleya-spaced` are updated together, as `kleya update` does. An older `kleya` refuses the answer to `Status` of a newer daemon, because it does not know `store_dir`. On a Node, `kleya` and `kleya-spaced` have to be updated together for the same reason.
- `fsync` and `F_FULLFSYNC` work on an external APFS volume as on an internal one. Some USB enclosures confirm a sync before the data is safe, and nothing can tell.
- macOS can ask whether a program may use files on a removable volume. A refusal is an error of the operating system, and is reported as such with the path.
- The user mounts a disk at the same path each time, as macOS does unless another volume has the name. Otherwise the line has to follow the path.
- On 2026-12-26 only `kleya` reads `config.toml`: its loader is in `kleya-cli`, and `kleyad`, `kleya-spaced` with its worker, and `kleya-noded` have no code that looks for the file.

**Decisions** of the user, 2026-12-26

- *The place is a setting.* **`store_dir` in `[spaces]`, and in `[spaces.<name>]` for one Space.** It can be read, copied and kept with the other settings.
- *A record beside the setting.* **Kleya notes where each store really is, and never edits the configuration.** A changed line is then noticed.
- *The move has no path.* **Change the line, unmount, run `kleya space store move <name>`.** The place is written down once.
- *A difference stops the mount.* **It shows both places and gives the command.** An empty store is never begun while the old one exists.
- *A disk that is not connected.* **Say so, and write nowhere else.**
- *No question at the first mount.* **A new store is made, and the command prints where.**
- *A renewal goes on, with a warning* (decided on 2026-12-27). **A difference stops every mount that opens a store, and not one that only renews the grant of a mounted Space.** The store that counts is open, and a grant that ends would unmount the Space while programs use it.

**Decisions** of the author

- *The form of the setting.* **Exactly the one that the user gave.** It has no conflict of names today, because the name of a Space cannot have an underscore. The rule that every setting has one keeps it so.
- *`kleya` reads, the daemon compares.* **The setting travels in one request of its own, `use-store-dir`.** A field in `AttachGrant` would also come from controllers of Nodes, whose setting is about another machine, and an older daemon would refuse every grant that has it.
- *A renewal asks twice.* **`kleya` looks again right before it sends the grant.** The key store and the bucket can take long in between, and the Space can be unmounted meanwhile. The attach would then open a store, or begin one, at a place that the setting does not name. A field in `AttachGrant` is not needed for that, because the daemon refuses a grant that is sealed for its former key.
- *An attach finishes a takeover.* **The user has named that place already.** An attach without `kleya` would otherwise begin an empty store beside the old one after a crash.
- *Say how to end two stores, and do not merge them.* **Each message has commands that keep the edits of both.** The daemon has no key at that moment and cannot tell which store is wanted.
- *A move is not needed without a store.* **The next mount uses the new place.** There is nothing that could be left behind.
- *Drop `XDG_STATE_HOME`.* **The state directory is the same for every program.** A record in a directory that depends on the environment would be missed by whoever lacks the variable, and that is the failure to be ended. The cost is one step at the update for whoever used it.
- *A list of accepted file systems.* **APFS, ext4 and XFS.** A list of refused ones would accept every one that nobody has thought of. The simulated power failures have run on ext4 and XFS. APFS is on the list without them, because it is the file system of every supported Mac.
- *Accept `noowners`.* **Say what it means, and go on.** It is the default for external disks, and the content is encrypted. Refusing would exclude the case that this change is for. The [manual of `diskutil`](https://www.unix.com/man-page/osx/1/diskutil) has the default and the command that changes it.
- *Compare by reading back.* **It doubles the time and is not optional.** The old store may have the only copy of an edit and is deleted right after.
- *No setting for a Node in `attach`.* **Write it on the Node, and run the command there.** An instance volume loses unflushed edits when the instance stops, so choosing one should be a step of its own.

**Open questions**

None of them holds up the implementation.

- *Should an attach notice that this host had a store that it does not find?* The rule of the user that no empty store is begun while the old one exists has one gap: an old store below a variable that this shell does not have and that no line names. After `--offline` or a crash, the leases in the bucket still name this host. `WorkspaceLeaseManager::attach` reads such a lease before it replaces it, so an attach with a new store can tell. It cannot refuse, because a store that was lost or given up leaves the same lease. **Recommendation:** yes, as a warning and a change of its own. It would close the case that is left at the [update](#for-the-update).
- *Should `store move` unmount and mount a Space by itself?* It would save two commands. It needs the grant, the mountpoint and the lease mode of before, and a rule for each failure between them. **Recommendation:** not now. Add it as an option once the move has proven itself.
- *Should a Node use its own setting without `store move`?* An attach from the controller could have the Node read its `config.toml`. **Recommendation:** no. A Node has none unless somebody writes it by hand, and one command more is then no burden.
- *How long does `kleya` look below `XDG_STATE_HOME`?* **Recommendation:** remove it with the first minor release after the one that has this change. A store there can still be taken over by naming its directory.
- *Should a daemon end by itself when the place of its store vanishes?* Programs would then see a dead mount instead of errors. **Recommendation:** no. Files in the kernel's cache stay readable, and the user decides when to unmount.
- *Should an attach notice that a store is older than the last one?* The lease marks lie on the system disk and could show it, for a store that another user of the Mac has put back and for one from a backup. **Recommendation:** yes, as a change of its own, because it also concerns the default place. Until then, whoever shares a Mac should enable owners on the volume.
- *Should HFS+ and Btrfs be accepted?* Older external disks have the first, and some Linux distributions use the second by default. The default place works on both already. **Recommendation:** each only after the simulated power failures have run on it.
