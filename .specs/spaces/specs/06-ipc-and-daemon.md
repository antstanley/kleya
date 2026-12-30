# 06 — Local Spaces IPC, Daemon Lifecycle and CLI Dispatch

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../07-error-model.md`](../../07-error-model.md).

`kleya-spaced` exposes no human CLI; every operator and agent action runs through `kleya space ...` and communicates with `kleya-spaced` over owner-only `0600` Unix sockets using versioned `SpaceIpcRequest` / `SpaceIpcResponse` frames (`ipc_version = 1`).

---

## `kleya space` command mapping

```text
kleya space init <name> --bucket <bucket> [--prefix <prefix>] [--endpoint-url <url>] [--region <r>]
                 [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>]
                 [--vcs git|jj|both] [--cache-max-gib <n>] [--no-commit-signing]
                 [--author-name <name> --author-email <email>]
kleya space mount <name> [--mountpoint <path>] [--ws <ws>] [--copy] [--lease-mode strict|optimistic]
                  [--site <label>]
kleya space unmount <name> [--force] [--offline] [--discard [--yes]]
kleya space status <name> [--json]
kleya space ws attach <name> <ws> [--lease-mode strict|optimistic] [--takeover] [--from <revision>]
kleya space ws flush <name> <ws>
kleya space ws release <name> <ws>
kleya space ws list <name> [--json]
kleya space attach <name> --node <handle> (--ws <ws>... | --shared-write [--ws <ws>])
                   [--mountpoint <path> | --no-mount] [--copy] [--lease-mode strict|optimistic]
                   [--grant-ttl-hours <hours>] [--site <label>]
kleya space store move <name> [--json]
kleya space scratch path <name>
kleya space scratch clean <name> [--host-files]
kleya space artifact publish <name> <file> [--key <relpath>]
kleya space artifact list <name> [--json]
kleya space artifact get <name> <key> <dest>
kleya space quarantine list <name> [--json]
kleya space quarantine restore <name> <ws>@epoch-<E> [--host <endpoint_id>] [--ws <ws>] [--dry-run] [--json]
kleya space quarantine delete <name> <ws>@epoch-<E> [--host <endpoint_id>] [--yes] [--discard-commits]
kleya space creds sync <name> --preset <name[=variable]>... [--ttl-hours <hours>] [--persist-s3] [--node <handle>]
kleya space creds revoke <name> [--node <handle>]
kleya space verify-commit <name> <rev> [--json]
kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
kleya space exec --ws <ws> [--no-watch] [--no-host-files] <name> [-- <program> [arg...]]
kleya space gc <name> [--dry-run]
kleya space recover <name> [--copied | --ws <ws> [--mark <epoch>:<updated_at>:<root_snapshot>] [--accept-loss]
                           | --shared [--mark <slice>:<seq>:<updated_at>:<root_snapshot>]... [--accept-loss]
                           | --lost-record [--dry-run] [--revoked <endpoint_id>@<time>]... [--keep <endpoint_id>]...]
kleya space members <name> [--json]
kleya space revoke <name> (--node <handle> | --member <endpoint_id>) [--allow-undelivered] [--yes]
kleya space rotate-keys <name> [--allow-undelivered] [--yes]
kleya space daemon status <name>
kleya space daemon stop <name> [--force]
```

`kleya space init` persists `SpaceConfig` atomically at `~/.config/kleya/spaces/<name>.json` (`0600`, overridable via `KLEYA_SPACES_DIR`; a command that reads it refuses a file whose `space_name` is not `<name>` with `ConfigInvalid`), stores `KeyEnvelope` in the selected `--key-store` (default `file` at `~/.config/kleya/spaces/<name>.key`), and publishes the initial `manifest.sealed` via `kleya-spaced worker`. It needs `kleya-spaced` in `capabilities.bin_dir`. `kleya space mount` defaults `--mountpoint` to `~/space/<name>`.

**`init` creates and never replaces.** `kleya space init <name>` returns `ConfigInvalid` (2) if the host has `<name>.json`, `<name>.key` or `<name>.access`, or on macOS a keychain item of the service `dev.kleya.space.<name>`. The one exception is an `init` that did not finish, which is described below. It looks before it changes anything on the host or in the bucket. Every directory entry counts, also a symbolic link that leads nowhere, and `init` stops if it cannot look. The message names what is there and what the user may have wanted: `kleya space mount <name>`, a change in `<name>.json`, or another name. It proposes `mount` only if the configuration can be used and the root key is where the configuration says, as far as `init` can see without reading the key. Otherwise it names what is missing or damaged.

`init` goes through these steps in this order:

1. **This host.** The check above, the `--key-store`, and a trusted `kleya-spaced`. Without one, `init` exits `2` and names `kleya cap enable spaces`.
2. **The prefix.** A worker (`init-check`) says whether the prefix is [empty](03-sparse-storage-and-s3.md#s3-prefix-layout). If it is not, `init` exits `2`. If the bucket does not exist, cannot be reached or may not be listed, it exits `74`. A `kleya-spaced` that is too old to look also ends `init` with `2`, and the message names `kleya cap update spaces`.
3. **The configuration, then the key**, each only if nothing has its name. Of two `init` on one host, one goes on and the other refuses.
4. **The manifest**, with `If-None-Match: *`. If the store does not confirm the upload, whatever the reason, the worker reads `manifest.sealed` once. A manifest that this root key signed counts as stored, because a repeated request of its own is refused like that of another host. If it has another `--vcs`, another `init` for the same Space came first, and `init` exits `2` and says so. A manifest of another key is a refusal (`2`). Without a manifest, or if it cannot be read, `init` exits `74`. The upload may take `INIT_UPLOAD_SECONDS`, and the read after it `INIT_READ_BACK_SECONDS`. Before the upload, also on a repeat, `init` writes both files and their directory to the disk. If that fails, it exits `74`, uploads nothing and keeps both: another `init` on this host may already use the key.

Nothing is written before step 3. Each of the two worker requests ends after `INIT_WORKER_SECONDS`, with exit `74`. stdout says `initialized space '<name>'` only after step 4, so exit `0` means that the manifest is stored.

Two hosts can find the same prefix empty. The store then accepts one manifest, and the other host gets the refusal of step 4.

| Prefix | Exit | Message |
|---|---|---|
| Holds a Space or parts of one | `2` | `'s3://my-bucket/work/' is in use: it has 'manifest.sealed'. Nothing was changed. For a new Space, use another prefix: kleya space init work --bucket my-bucket --prefix work-5c1e09ab` |
| Cannot be looked at | `74` | `cannot tell whether 's3://my-bucket/work/' is empty: <reason>. Nothing was changed. This needs s3:ListBucket for the prefix 'work/*'` |
| Taken by another host in step 4 | `2` | `another host has made a Space in 's3://my-bucket/work/'. The root key in '<path>' stays and opens nothing there. Set "prefix" in '<path>/<name>.json' to 'work-5c1e09ab', then run: kleya space init work --bucket my-bucket` |
| Not known to have the manifest | `74` | `the manifest is not known to be in 's3://my-bucket/work/': <reason>. The configuration and the root key stay. To finish, run: kleya space init work --bucket my-bucket` |

A printed command has every option that the user gave, also the global `--config`, each quoted for a POSIX shell, so that it works as printed. The one that follows a change of `prefix` in the file leaves out `--prefix`. The proposed prefix is the one that is in use, or the name of the Space if there is none, with the first eight digits of the new `space_id`. The name of the object found comes from `SPACE_LAYOUT_NAMES`, not from the bucket.

**Finishing an `init`.** If the host has a valid `<name>.json`, its root key and no `<name>.access`, `init` does not refuse at once. It opens the key and looks at the prefix that the file names. It never makes another key. A `kleya-spaced` that does not know `is_repeat` ends it with `2`, and the message names `kleya cap update spaces`.

| Prefix | `init` |
|---|---|
| Empty | Stores the manifest and exits `0`. stderr says `finishing space '<name>' with the root key that is on this host` |
| A manifest that this root key signed, or any manifest beside an access record that it signed | Exits `2`: `space '<name>' is complete. To use it, run: kleya space mount <name>` |
| No manifest and no access record, but records that open with this key | Stores the manifest, as for an empty prefix. Such a prefix is left if `manifest.sealed` was lost |
| No manifest, but an access record that this root key signed | Exits `2`: `space '<name>' has changed its keys since it was made, so init cannot store a manifest for it. It can be used without one, with default settings: kleya space mount <name>` |
| No manifest and no access record, and records of which this key opens some and not others | Exits `2`, stores nothing and says how many records there are of each kind. The Space can be mounted without a manifest |
| Anything else | Exits `2`, with the message for a prefix taken by another host |
| Cannot be looked at | Exits `74`, with nothing changed: `cannot tell what is in 's3://my-bucket/work/': <reason>`. This also needs `s3:GetObject` |

An access record is `access.signed` or one under `access-held/`. Both say that the first keys are not the current ones, and a manifest sealed with them would keep every host out. For the records the worker opens up to `INIT_RECORDS_READ_MAX` objects under each of `roots/`, `leases/` and `peers/`. An object larger than `ACCESS_RECORD_BYTES_MAX` is not read and counts as one that does not open. There must be at least one, and all of them must open.

An option that is given must agree with the file, and an option that is left out is taken from it. Otherwise `init` exits `2`, names the option and the file, and changes nothing. A region from `KLEYA_REGION` counts as given. `--vcs` is the exception: only the manifest has it, so it applies as given, and is `both` if it is left out. The messages above repeat it. A `kleya space mount` that a message of `init` names has the `--config` that the user gave, because that file can name the [place of the local store](05-loopback-nfs-and-recovery.md#place-of-the-local-store).

A configuration without a key, or a key without a configuration, is refused. If storing the key failed, `init` has removed the configuration again. If `init` was interrupted between the two, no key existed: move the configuration away and repeat `init`. `init` never deletes a key.

Several `init` on one host can finish the same Space at the same time, with the same key. Ctrl-C ends the worker and exits `130`: before step 3 nothing was written, and later the same command finishes the Space.

Without `--author-name` and `--author-email`, `init` takes `user.name` and `user.email` from the global Git settings of the user as `author_template`, if both exist. Files that these include count too. stdout ends with `commits are made as 'Name <email>'`, or with a line that starts with `no author: commits get an invented one` and names the two options, `author_template` and its file. It does not suggest a second `init`, which would not change the author. Git settings that contain `{workspace}`, or that are not a valid author, are not taken: the first would be replaced in commits, although the user has it literally.

**Attaching without a manifest.** If the prefix has no `manifest.sealed` and this host has nothing of the Space, `kleya-spaced` looks, before it writes there, whether the prefix is [empty](03-sparse-storage-and-s3.md#s3-prefix-layout).

- **It is empty, and this host has nothing of the Space**, neither an attached or suspended Space nor a local store. `kleya-spaced` refuses. `kleya space mount`, `kleya space attach` and every other command that attaches exit `2`: `there is nothing of the Space 'work' in 's3://my-bucket/work/'. If it already holds work, check "bucket" and "prefix" in 'work.json'. If its init did not finish, run: kleya space init work --bucket my-bucket`.
- **In every other case**, also if the prefix cannot be listed, the Space is attached with the default settings: workspaces for `git`, and no ignore patterns or copy windows of the Space. An owner is never kept from work that is there, and edits that a host still holds are stored. `status` then has `manifest_missing`. `kleya space mount` says on stderr, and `kleya space status` in a line of its own: `the Space 'work' has no manifest, so its settings are the default ones. To store one, run on the host with its root key: kleya space init work --bucket my-bucket`. If the Space has changed its keys, `init` cannot store one, and only the first sentence is said. A host knows that if its grant names later keys or if it has `<name>.access`; on another one that was attached before the change, the command is still named, and `init` refuses it. A host without the configuration of the Space says `<BUCKET>`. A new manifest counts from the next attach on.

A manifest that is there but cannot be read or does not verify fails the attach.

**Default lease mode.** `kleya space mount` defaults to `optimistic`, or with `--copy` to `strict`: it runs on an operator's own machine, which may sleep or lose its network, and it keeps its workspace writable while offline. `kleya space attach --node` and `kleya launch --space` default to `strict`, because a Node that loses its network is usually about to be replaced. `kleya node harness --space` has no `--lease-mode`: it leaves a workspace that the Node holds in its mode, and attaches any other as `strict`. `kleya space ws attach` without `--lease-mode` uses the mode with which the Space was last mounted or attached on that host, and `strict` if there was none. `--lease-mode` overrides each default, for example `optimistic` for a Node with an unreliable connection. The daemon applies a new mode at once, and the next flush records it in the lease. What the modes mean is in [Lease heartbeats and offline limits](05-loopback-nfs-and-recovery.md#lease-heartbeats-and-offline-limits).

**`--shared-write`** signs a grant for the whole Space, which includes the [shared slices](02-namespace-and-vcs.md#shared-slices): branches, tags, `jj` operations, `artifacts/` and `shared/`. Without it, the grant is limited to the workspaces named with `--ws` ([What a grant for a Node allows](04-mesh-and-credentials.md#what-a-grant-for-a-node-allows)). `kleya space members` shows `shared-write` for a member with an unlimited writer grant, and `kleya space status` shows it for this host.

**Mountpoint on a Node.** `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` mount the Space where it was mounted there before, or else at `~/space/<name>` of the Node's user, which `kleya-spaced` resolves. `--mountpoint <PATH>` of `kleya space attach` replaces that. `kleya space attach --no-mount` attaches the Space without a mount, for a Node that may not mount or that only serves chunks to others. A Space that is mounted already stays where it is, and `--mountpoint` with another path or `--no-mount` is then refused (`2`). If the directory exists and is not empty, nothing is mounted and the command fails (`2`). A `.DS_Store` of the macOS Finder does not count.

`kleya-spaced` applies the last two rules to every `attach-grant`, because it cannot tell a Node from the machine of the owner. `kleya space mount` therefore follows them too. A Space attached with `--no-mount` forgets where it was mounted before.

**`exec`** starts the program with the terminal and streams of `kleya`, asks the daemon every `EXEC_LEASE_POLL_SECONDS` about the workspace (`ws-lease`), and exits with the status of the program. The program starts in `ws/<ws>` of the mount, or in the current directory if that is inside this workspace. If the Space is not mounted, `exec` starts nothing and exits `2` with the command that mounts it. Without a program it starts the login shell of the user. With `--no-watch`, `exec` replaces itself by the program, so that signals and the exit status are those of the program. Variables of the synced packet replace those of the caller, and if it has one of the `agent` preset, the others of that preset are removed, so that a program never has two logins. `kleya-spaced` refuses a packet with a variable that a [secret may not have](../../11-credentials-and-sso.md#stored-secrets), instead of leaving it out.

`kleya node harness --space` and the shell of `kleya launch --space --connect` pass the hidden option `--own-variable VARIABLE` to `exec` on the Node, once for each variable of the [secrets that they deliver](../../11-credentials-and-sso.md#secrets-for-programs). `exec` keeps these variables of its own environment and leaves out those of the packet. If one is of the `agent` preset, it leaves out all of that preset from the packet. `JJ_USER` and `JJ_EMAIL` follow `GIT_AUTHOR_NAME` and `GIT_AUTHOR_EMAIL`. An operator who names a secret for one program so gets it whatever the Space has. If an own variable is absent from the environment, nothing is started (`74`). A Node whose `kleya` is older refuses the option (`2`) and starts nothing.

When the workspace is `paused` or `fenced`, it sends the program `SIGTERM`, then `SIGKILL` after `EXEC_STOP_GRACE_SECONDS`, and exits `75`. If the program cannot be stopped, for example because it runs as another user, `exec` says so and exits `75` all the same. It then restores the settings and the foreground process group that the terminal had before. Only the program itself is signaled, not what it has started. A program is not started in a workspace that is already paused or fenced; that exits `75` too. `exec` leaves the program running if the daemon cannot be reached or does not hold the workspace, because a daemon restart does not mean the lease was lost. The daemon answers `ws-lease` without waiting for a flush, and says `fenced` as soon as it has verified the lease of the new holder. With `--no-watch`, `exec` does not ask about the workspace after the start, and the program gets read-only errors from the mount. `kleya node harness --space` and `kleya launch --space --connect` start their program with it, so that a short loss of the network does not end a session. The program gets the settings for [host files](09-host-files.md), unless `--no-host-files` is given. When the directory of a workspace is created, stderr names it once and says that it is not encrypted. stderr also says which packages in the mount the next install will delete. A daemon from before host files gives none, which `exec` says before it starts the program. On Linux, stderr also names a build of Cargo that [waits for itself](09-host-files.md#a-build-that-waits-for-itself).

**What an unmount keeps.** `--offline` and `--force` change how a Space is unmounted, never whether edits are kept. When a local store is [retained](05-loopback-nfs-and-recovery.md#retained-local-store), `unmount` says so on stderr, names the unflushed workspaces, unpublished areas and edits in quarantine, and exits `0`. A plain `unmount` still fails, and changes nothing more, when a flush cannot be confirmed.

**`--discard`** deletes the store even if something in it is not stored. An attached Space goes through the usual teardown first: the flush is tried unless `--offline` is given, a failed flush does not stop the command, and a busy mountpoint still does without `--force`. The command first asks for confirmation, naming the Space and what would be lost, or saying that the contents cannot be listed if the daemon does not run or has no key for the store. The question defaults to no; declining, or having no terminal without `--yes`, exits `10` and changes nothing. `--discard` also deletes a store left by an earlier run, for which `kleya` starts the daemon if necessary. Without a running daemon and a store it exits `3`. It is the only option that deletes a store with something in it that is not stored, and `kleya terminate` never sends it. A store that is kept only for its quarantines needs no `--discard`: once the last one is [deleted](#single-quarantines), a plain unmount deletes the store.

**The place of the local store.** `mount`, `store move` and `status` read `store_dir` from the [configuration](../../03-configuration.md#canonical-schema) and compare it with [where the store is](05-loopback-nfs-and-recovery.md#place-of-the-local-store). `mount` does so before it asks for the root key. If the two differ and there is a store, `mount` exits `2`:

```text
$ kleya space mount work
the local store of space 'work' is not where the configuration says. Nothing was mounted or changed.
  it is at:            '/Users/me/.config/kleya/spaces/work'
  it should be at:     '/Volumes/usb/kleya/work' (spaces.store_dir in '/Users/me/.config/kleya/config.toml')
to move it there:      kleya space store move work
to leave it there:     set spaces.work.store_dir to '/Users/me/.config/kleya/spaces'
```

The first way has `--config` with the file, unless it is the one that `kleya` finds by itself. If no line names a place, the message says `(no store_dir in '<file>')` or `(no configuration file)`. If the Space is attached without a mount or suspended, the message says so, and gives the commands to [unmount it first](05-loopback-nfs-and-recovery.md#moving-the-local-store). If it is mounted, `mount` only renews the grant: it says `The Space stays mounted with it, and only its grant is renewed.` in place of the second sentence, gives the same commands, and goes on. For `mount --copy` of a [local copy](#local-copies) it says `The local copy goes on with it, and only its grant is renewed.` `unmount` compares nothing, so a Space can always be unmounted.

**A new store.** If there was no store before the attach, `mount` says on stderr where it was made once the Space is mounted, with the volume, so that a mistyped path or a disk that is not connected is noticed. It asks nothing. The second line is printed only if no place was recorded for the Space on this host before:

```text
made a new local store for space 'work' at '/Users/me/.config/kleya/spaces/work' (volume '/', apfs, 212 GiB free)
if an earlier version of Kleya kept a store of it on this host with XDG_STATE_HOME set, that one is still there. To use it, unmount the Space without --offline, set spaces.work.store_dir to '<XDG_STATE_HOME>/kleya/spaces', and mount again. Edits there that the bucket does not have are then in quarantine, if their workspace has been attached with another store since, as by this mount: `kleya space quarantine list work` shows them, and `kleya space quarantine restore work <QUARANTINE>` brings them back
```

The place in the first line is the `store_dir` that `Status` has after the attach. If two commands with different settings mount a Space without a store at the same moment, one store is made, at the place that the later comparison has recorded. The command whose setting names another place says so in a warning, and leaves the volume out of its first line.

**`XDG_STATE_HOME`.** `kleya` looks below it for one purpose, before `mount`, `store move`, `gc` and `recover` start a program for the Space. It does not look on a Node, whose daemons never went by it. If there is no store at the recorded place, and `$XDG_STATE_HOME/kleya/spaces/<name>/` has a store or lease marks and is not the place that the setting names, the command exits `2`, changes nothing and gives the line that is missing:

```text
an earlier version of Kleya has kept data of space 'work' in '/Volumes/usb/state/kleya/spaces/work', because XDG_STATE_HOME is set. Kleya no longer goes by that variable. To use it, set spaces.store_dir to '/Volumes/usb/state/kleya/spaces' in '/Users/me/.config/kleya/config.toml' and repeat the command
```

It names `spaces.<name>.store_dir` instead if `spaces.store_dir` is set to something else already. It also exits `2` if the variable names a directory that does not exist, no `store_dir` is set and nothing is recorded, because the disk may not be connected. The message says that, names the directory, and gives the command that goes on without the variable, for example `env -u XDG_STATE_HOME kleya space mount work`. If there is a store at the recorded place and another one below the variable, the command names the latter in a warning and goes on, unless the setting names it (row 9).

`gc` and `recover` need the lease marks and start no daemon that takes them over. So they also exit `2` while there is a `lease-marks.json` at the place that the setting names, with or without the variable, and name `kleya space store move work` as the command to run first. That takes the place over without a mount.

**`store move`** moves the local store of the Space on this host to the place that the configuration names, with every edit in it ([Moving the local store](05-loopback-nfs-and-recovery.md#moving-the-local-store)). It takes no path. The Space must not be mounted. `kleya` starts the daemon if none runs, and leaves it running for the next mount. The command asks nothing, because nothing can be lost: the old store is deleted only once the new one is complete, compared and in use.

```text
$ kleya space unmount work --offline
$ kleya space store move work
copying 12.4 GiB from '/Users/me/.config/kleya/spaces/work' to '/Volumes/usb/kleya/work' (volume '/Volumes/usb', apfs, 1.6 TiB free)
this volume ignores owners: other users of this computer can delete or replace the files there, but not read their content; `sudo diskutil enableOwnership '/Volumes/usb'` changes that
copied 3.1 of 12.4 GiB
comparing the copy
the local store of space 'work' is at '/Volumes/usb/kleya/work'
$ kleya space mount work
```

The last line of the move goes to stdout and everything else to stderr, with a line of progress every `STORE_MOVE_PROGRESS_SECONDS`, also while it compares (`compared 3.1 of 12.4 GiB`), checks (`looking at both places`) and deletes (`deleting what does not count any more`). A move that is over within the first answer prints only the last line and any remark on the volume. If the store is where the configuration says, only the last line is printed. Without a store the command records the place and prints `space 'work' has no local store on this host; the next mount makes it at '/Volumes/usb/kleya/work'`. `--json` emits `JsonData` with `space_name`, `store_dir`, `copied_bytes` (`0` if nothing was copied) and `leftover`, which is the path of an old store that could not be deleted, or `null`.

| Outcome | Exit |
|---|---|
| The store is at the new place, or was there already. An old store that could not be deleted is a warning | `0` |
| The Space is mounted or suspended and the setting names another place, the present place is missing, there are two stores, a daemon of an earlier version uses one of the places, or the new place fails a check. The old store counts | `2` |
| A workstation has neither a configuration nor a state directory for the Space | `3` |
| Copying or comparing failed, there is too little room, another move is under way, or the daemon was told to end. The old store counts | `74` |
| The record was replaced but could not be synced. Both stores are kept, and the message names both. Repeating the command settles it | `74` |
| Interrupted. The old store counts and the copy is deleted. If the new one counted already, the command finishes with `0` | `130` |

Repeating the command after any of these is safe. After an interruption the copy begins again.

`kleya space status` shows the place as `store_dir=`, and `--json` as `store_dir`. If the configuration names another one, it also shows `configured_store_dir=`, and stderr has the command that moves the store. `--json` always has `configured_store_dir`. If the place is missing, the command fails with the [message](05-loopback-nfs-and-recovery.md#place-of-the-local-store) that says so, with or without a running daemon.

**On a Node** nothing creates a `config.toml`. `RemoteMachine` cannot write one, because it refuses files in `.config/kleya/`, and the setting of the controller is not sent, because it names a disk of another machine. To use an instance volume, for example:

1. In `kleya connect` or `kleya node exec`, create a directory on the volume that belongs to the user of the daemons, and write `store_dir` into `~/.config/kleya/config.toml` of that user.
2. Run `kleya space store move <name>` there, also if the Space was never attached on that Node. That records the place in `/var/lib/kleya/spaces/<name>/store-location.json`, where the units and `kleyad` find it. If the Space is attached, run `kleya space unmount <name> --offline` first.
3. Attach the Space from the controller, again if it was attached before, because an unmount takes the grant away.

`kleya space attach --node` and `kleya launch --space` go by the record of the Node. If its configuration was changed and nothing was moved, they go on with the store that counts, and only `kleya space status` on the Node shows the difference. What is on an instance volume is lost when the instance is stopped, with every edit that is not in the bucket. The place is then missing, and `kleya space unmount <name> --discard` on the Node gives it up.

**`ws flush`** has the kernel write back the mount within `OS_UNMOUNT_TIMEOUT_SECONDS`, as an unmount does, waits for a flush that is under way, and returns once every edit made before the command is stored and confirmed. It waits neither for the gap between flushes nor after a failure. If the Space has [refused writes](05-loopback-nfs-and-recovery.md#refused-writes) of this workspace that no command has reported yet, it stores everything else, names the files and exits `74`:

```text
error=io: io error: 2 files of workspace 'agent-1' lack something that programs have written: 'target.log' (no room on the disk), 'src/a.rs' (no room on the disk). Everything else is stored. Look at these files, write them again and repeat the command
```

Repeating it succeeds if nothing else was refused. The files stay in `refused_writes`.

An interrupt ends the wait of the command with exit `130`, and the flush goes on. The same holds for `mount` once the attach was sent, `ws attach`, `ws release`, `unmount` and `daemon stop`, which can wait for a flush, and on a [local copy](#local-copies) for passes: the daemon carries out what it was asked for, and stderr says so. `kleya-spaced` flushes a workspace by itself soon after each edit (see [Flush](03-sparse-storage-and-s3.md#flush)), so the command is for a caller who needs to know that everything is stored.

**`refused_writes`** in `status --json` and in the answer to `unmount` lists the files that [lack a refused write](05-loopback-nfs-and-recovery.md#refused-writes), the latest first, at most `REFUSED_WRITES_MAX` and `REFUSED_WRITES_BYTES_MAX`, and `refused_writes_left_out` has the number of the others. Without `--json`, both commands, and `kleya terminate` for a Node, name up to `REFUSED_WRITES_NAMED` files on stderr, with the workspace, the reason and what to do: write the file again, or delete it. A program that has synced the file was told, and may have repaired it by writing the same place again. `kleya-spaced` cannot know that, so the message says "may lack".

An earlier `kleya` cannot read an answer with these fields. They are left out while there is nothing to say.

**`ws release`** stores the workspace with its [contribution](02-namespace-and-vcs.md#contributions) first, and fails if it cannot. It then warns if `repo/` is still unpublished, and names what the next host will not have, such as a stash.

**No daemon serves the Space.** A command that only a running daemon can answer exits `74`, and so does `status` if nothing of the Space is kept on this host. The message names the Space and `kleya space mount <name>`. On a host that has no settings for the Space, it also says to check the name, and how a Node gets the Space. `exec` exits `2` with a message of its own.

**A `kleya-spaced` of another build.** Updating `kleya` does not end a mounted Space, so a daemon may be older than the `kleya` that asks it. Most requests work all the same, and nothing is compared before them. Two failures can come from the difference: the daemon could not decode the request and answers `invalid` with a reason that begins with `invalid SpaceIpcRequest JSON:`, or `kleya` cannot decode the answer. Only then does `kleya` look up the revision of the daemon with `ListCapabilities`, for at most `REVISION_ASKED_SECONDS`. If it is another one than its own, the command fails with `RevisionMismatch` (74):

```text
kleya-spaced of space 'work' is of build 33804d0e7f58 and this kleya is 1191c52c2da1, and they do not understand each other in this. The Space stays as it is. To give it the new one: kleya space unmount work, then kleya space mount work with the options that it had
```

- For a Node it names the three commands that a Space there needs, `kleya cap update spaces --node <node>`, `kleya node exec <node> -- kleya space unmount work` and `kleya space attach work --node <node>`, and says to repeat `--ws` or `--shared-write`. A `kleya` on a host that got the Space from its owner, such as a Node, cannot mount it. It gives the same commands for the machine of the owner. `attach --copy` to a Node whose daemon makes no local copies exits `2` and names the first two, because the command itself is the attach.
- If only the answer could not be decoded, the daemon may have done what was asked, such as an unmount. The message says so, in place of `The Space stays as it is.`
- A command that goes on without the answer names both builds where it says why. That is `attach` for a Node that does not tell what it has, and the notice of `revoke`, `rotate-keys` and `recover --lost-record` to each host. `kleya status` and `kleya terminate` do not look the revision up: the first has it in `--json`, and the second has room for a short reason only.
- Every other `invalid` answer keeps its text and its exit code, whatever the builds are. So does a command that already knows what to do with an earlier daemon, such as `exec`, `store move` and `mount`: these look at the same reason first. The daemon therefore goes on to send the reason as it is.
- If both are of the same build, or the revision cannot be found out, the message and the exit code are those of the failure.
- A build is a commit, so `kleya` cannot see which of the two is older. The user documentation says to update `kleya` if a new mount does not help.

**`status`** shows each workspace that the host holds, or held until it was fenced, with its state, its unflushed counts, its last flush by this host and the error of a failed one:

| State | Meaning |
|---|---|
| `clean` | Every edit is in a confirmed snapshot |
| `pending` | Edits wait for the next flush |
| `flushing` | A flush is under way. The counts are of edits that no confirmed snapshot has |
| `failing` | Edits wait, and the last flush failed or the last heartbeat found a lease that it cannot accept. A failed flush is repeated by itself. The workspace is read-only if another host has taken it. Also, with or without edits, if the [local store could not be synced](05-loopback-nfs-and-recovery.md#syncing-the-local-store): nothing is changed or uploaded until the Space is mounted again |
| `paused` | The lease of a `strict` workspace could not be checked in time. The workspace is read-only until a check succeeds, and keeps any edits that wait |
| `fenced` | Another host has taken the workspace, and every edit made here is in quarantine. It stays `fenced` until it is attached again |
| `suspended` | Edits wait for a grant |

A `clean` workspace shows an error too if the last heartbeat could not accept its lease. The command also lists the unpublished areas, and `ws/.quarantine/` if edits are in quarantine. If there is something to say about `repo/` and `artifacts/`, a line follows:

```text
shared state=<state> last_published=<time> last_applied=<time> diverged_refs=<refs> conflict_paths=<paths> local_only=<names> last_error=<error>
```

**The bucket cannot be used.** An error of the store names one of six reasons (`StoreBarrier`): `the AWS login has expired`, `the file with the AWS login is damaged`, `there are no AWS credentials`, `the clock of this host is wrong`, `the store refuses access`, or `the store cannot be reached`, which also stands for the service that gives the credentials. The first three are followed by what helps. The second names the file, and `kleya-spaced` has already tried to [repair it](../../11-credentials-and-sso.md#the-file-with-the-aws-login). What helps depends on where `kleya-spaced` has its credentials from: `aws sso login --sso-session NAME` if the profile names an `[sso-session]`, `aws sso login --profile NAME` if it names the start URL itself, `aws login --profile NAME` for a `login_session`, and otherwise the profile, the environment of `kleya-spaced`, the grant or the machine itself. For the machine it names the instance profile, because no login helps on an EC2 instance. A `source_profile` is followed, and its keys win over a login that it names too, as for the SDK. The text never has a token or a request ID. After such an error, the next request reads the login anew, so that the daemon goes on as soon as somebody has logged in. `status` without `--json`, and every other `kleya space` command that fails for one of the six, says on stderr since when nothing was stored or read: the latest of the last flush, `last_published` and `last_applied`. A failed command asks the daemon for it for at most 2 seconds, and leaves the line out if none knows.

`clean`, `pending`, `publishing` and `failing` have the meaning that they have for a workspace. `incomplete` means that nothing waits to be stored, but this host cannot show shared branches or contributions of others, because commits of them are missing here. `last_error` then names one of the refs and says what to do. Only Git can tell that, so a host without a mount is never `incomplete`, and its `last_applied` moves as if nothing were missing. A contribution that waits for its large objects is not `incomplete`, and neither is one that was looked at before the first shared data came. A contribution that lacks commits is tried again as soon as a new root of `union-cas` was read. A workspace that this host has taken over is not taken over a second time, so if commits were missing then, the state stays until the workspace is released. It keeps nobody from giving the Space up, and `last_applied` does not move meanwhile. If the last pass has failed, the state is `clean` and `last_error` has the reason of that, because what is missing may be in the bucket by now. A host with an unlimited grant publishes also without a workspace. On any other, nothing waits while no workspace is held and the state is `clean`; the unpublished areas tell what only this host has. `last_applied` is when this host last had everything of the others. A limited grant gets that in two ways, the shared data and, only with a mount, the contributions of others; the earlier time counts, so that a failure of one is not hidden by the other. `diverged_refs` and `conflict_paths` name the copies that this host has made and that still exist. `local_only` names what stays here, such as a stash, an artifact that was not renamed into place, or a note of a host with a limited grant. If the Space is not attached, it reports a retained store and, from `store.json`, whether that may hold unflushed edits. This needs no running daemon.

`outdated` means that the Space has a newer [format](03-sparse-storage-and-s3.md#format-of-the-shared-data) than this `kleya-spaced`. Shared data is then neither published nor applied here, and `last_error` says why and what helps:

```text
this host is outdated: the Space is used with a newer Kleya, whose shared branches and files this one could damage (format 3, this host has 2). Your edits and commits here are kept. Update Kleya here, then run: kleya space unmount work, and mount it again
```

- If shared changes wait, the command in the message is `kleya space unmount work --offline`. That includes commits and artifacts that a workspace has not contributed yet. Of a host that may change everything, a plain `unmount` fails with `PublicationIncomplete` as long as they cannot be stored, and names `--offline` too. The local store is then kept with everything in it, and the next mount goes on with it.
- For a Node, `kleya` puts `kleya cap update spaces --node <node>`, `kleya node exec <node> -- kleya space unmount work` and the command that attaches the Space again in place of the last sentence. If the Node cannot run the programs of this machine, because one of the two is a Mac, the first command is `kleya node exec <node> -- kleya update --yes --version <version>`, with the version of this `kleya`. On a host that got the Space from the machine of its owner, `kleya` says to run the three commands there. `kleya terminate` counts a Space with waiting shared changes as unconfirmed, as before.
- `outdated` wins over every other state of the shared data. `last_applied` does not move. `ws flush` and `ws release` treat it like `failing`: they store the workspace and name what is left.
- `ws attach` of a workspace that exists and that this host does not hold, and a `quarantine restore` of another host's, are refused with the same message and exit `2`.

`kleya status` has `shared data outdated` at the end of the line of the Space.

While the Space is attached under a live grant, a line shows what the grant allows (`shared-write` or its workspaces), its role and when it ends. `Status` carries that `SpaceGrant` as `grant`, and `--json` has its `role`, `workspaces`, `shared_write`, `site`, `issued_at` and `expires_at`, or `null` without one.

Then it prints one line for each source of chunks with its site, strategy, running attempts, hits, misses, failures, hedge wins and latency, and one with the site of the host, the reads that a rule has blocked, and the state of the chunk cache. `--json` has the same as `hydration` ([`HydrationStatus`](canonical-types.schema.json)), which is `null` if the daemon does not run or has had no grant since it started. A suspended Space has no sources.

**`scratch clean --host-files`** deletes the [host files](09-host-files.md) of all workspaces of the Space on this host, and nothing in the mount. It asks no question, because everything can be made again. Programs that use them fail. Without a running daemon it starts one, which deletes what an earlier one has left, and then ends it. It exits `74` if something could not be deleted, and `3` if this host has never had the Space.

**`status`** shows a line `host-files ws=<ws> pnpm=<bytes> uv=<bytes> cargo=<bytes> path=<path>` for each workspace that has a directory for host files, with `>` before a size that was not added up within `HOST_FILES_COUNT_TIMEOUT_MS`, and a line `host-files left path=<path>` for what could not be deleted. `--json` has them as `host_files`.

**`artifact publish`** and **`artifact get`** copy through the mount, as [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) describes. `get` also writes a new file and renames it, so that `<dest>` has the whole artifact or stays as it was. Its unfinished file is beside `<dest>`, begins with `.kleya-get-`, and stays there only if the command is killed. A `<dest>` that is a pipe or device is written directly, and a directory is refused.

**`artifact list`** prints the keys of all published files, including those in directories. It asks the daemon with `list-artifacts`, because an NFS client may go on for some time by what it knew of a file. Each answer has at most `ARTIFACT_PAGE_BYTES_MAX` (32 KiB) of entries, and the next request names the last key. Files that were written directly to their path are not published. They are not on stdout. stderr says how many there are, names one, and shows how to publish them. The answer leaves out files in which macOS keeps [extended attributes](02-namespace-and-vcs.md#directory-layout-and-slice-routing), published or not, on every operating system: regular files whose name begins with `._` and is longer than that, and whose content begins with the four bytes `00 05 16 07` of the format AppleDouble. A file of such a name with other content is listed, and so is an empty one, which holds no attributes. If the content is not on this host, the daemon fetches its beginning, for at most `ARTIFACT_HEADS_SECONDS` in one answer, and lists what it could not look at.

**An empty workspace is named, with the command that helps.** After `mount --ws`, `ws attach`, `attach --node`, `launch --space` and `node harness --space`, `kleya` asks the daemon with `checkouts`. If the workspace has no file, stderr gets one line. It says what is missing, the command of `kleya`, and in the directory where the Space is mounted the commands [by hand](02-namespace-and-vcs.md#beginning-in-a-workspace):

| The repository has | The line |
|---|---|
| The branch that `HEAD` names | `workspace 'agent-1' is empty: git and jj find no repository in it yet. To check out 'main' there, run: kleya space ws attach work agent-1 --from main (by hand: cd <mountpoint>/repo && git worktree add --detach ../ws/agent-1 main && cd ../ws/agent-1 && jj git init --colocate)` |
| Other refs only | The same with `<REVISION>`, and `a revision` in place of `'main'` |
| No ref | `workspace 'agent-1' is empty, and so is the repository of the Space. To begin a project there, run: cd <mountpoint>/repo && git worktree add --orphan -b main ../ws/agent-1 && cd ../ws/agent-1 && jj git init --colocate` |
| Not been read from the bucket since the attach, and the branch that `HEAD` names is not there | The second line without the commands by hand, because they would not wait |

For a Node, the line begins with `on node 'dev', `, and its command with `kleya node exec dev -- `. It has the commands by hand only if there is no other, as `kleya node exec dev -- sh -c '<commands>'`. A Space made for `git` gets the commands without `jj`. stdout and the exit code stay as they are, also if the daemon does not answer or is too old to know the request. A [local copy](#local-copies) gets no such line.

**`ws attach NAME WS --from REVISION`** also makes the checkout, with the `git` and `jj` of the user who runs `kleya`, and with their settings:

1. It attaches the workspace. One that this host holds already stays as it is.
2. The workspace must be empty. If the revision is not there and the shared slices were not read since the attach, it waits for them, for at most `SHARED_READ_WAIT_SECONDS` (60).
3. `jj` must be 0.48.0 or newer (`JJ_CHECKOUT_VERSION`), if the Space was made for it. An older one was not tested beside a Git worktree.
4. It runs the commands of the table, with the commit that `REVISION` names. A new branch is made by a `git branch` before them. With `jj`, it then makes the [managed setting](02-namespace-and-vcs.md#jujutsu-jj-workspace-mechanics) of `jj`, because the daemon does so only at its next look.

stdout gets `checked out 'main' in workspace 'agent-1', at 8d481df2c1a0`, or for a new branch `checked out the new branch 'agent-1' in workspace 'agent-1', at 8d481df2c1a0`. If a step fails, or an interrupt ends it, what it has made is removed again: the files of the commit, `.jj`, the worktree, and the new branch if it is still at that commit. The workspace stays attached and is empty. Anything else that appeared in it meanwhile is not touched, and stderr says that it is there: `workspace 'agent-1' has files that the checkout did not make, and they stay there`. If Git has made no worktree, no file is removed.

| Failure | Exit |
|---|---|
| `REVISION` is empty, begins with `-` or names no commit, the Space is a local copy or not mounted here, the workspace has files, or with `git` a branch with its name is at another commit or checked out elsewhere | `2` |
| `git` or `jj` is missing, too old or fails, or the shared slices could not be read in time and lack the revision. The message has the error that the program printed | `74` |
| Interrupt | `130` |

**A workspace with a repository of its own** gets one line on stderr of `kleya space status`: `workspace 'agent-1' has a repository of its own, which is not the one of the Space: other hosts do not see its commits. How to bring them over is in the troubleshooting guide`. `--json` has all that the daemon answered under `checkouts`, or `null` if it did not.

**`checkouts`** is a request of its own and no field of `status`, because an older `kleya` refuses a `status` with a field that it does not know. The daemon answers from its store, without the mount and without Git.

**`quarantine`** lists, restores and deletes [single quarantines](#single-quarantines).

**`--site`** sets the [signed label](04-mesh-and-credentials.md) that `hydration.rules` match. `mount` defaults to `hydration.local_site`. The rules of the `SpaceConfig` take effect at the next mount or attach.

---

## Single quarantines

A quarantine is named `<ws>@epoch-<E>`, after the workspace and the epoch of the lease that the host had lost, together with the host (`QuarantineId`). `--host` takes the endpoint identifier or its first 8 or more characters. Without it, the quarantine of this host is meant. If this host has none of that name, `restore` takes the only one that there is, and `delete` asks for `--host`. If more than one fits, both commands name the hosts and exit `2`. All three commands ask the daemon of an attached Space. What they do to files is in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#restoring-and-deleting-a-quarantine).

**`quarantine list`** has the trees on this host and the records of all hosts in the bucket, because a host that has edits in quarantine may be gone. Each row has:

| Column | Meaning |
|---|---|
| Name | `<ws>@epoch-<E>` |
| Host | `this-host`, or the first 8 characters of the identifier of another one |
| Time | When the record was signed, or `-` without one |
| `files`, `bytes` | Files and symbolic links in it, and their size |
| `edited` | Files that were changed, created or deleted since the last snapshot that the host had confirmed, or `-` if that snapshot is gone |
| Place | `here+bucket`, `here` or `bucket`. Only trees of this host are `here` |
| Content | `complete`: the bucket has every file. `edits`: it has every edited file and lacks another one. `incomplete`: it lacks an edited file, or it cannot be told whether it does. `unknown`: there is no record, or this could not be found out |

`complete` and `edits` are certain for as long as the record exists. The daemon finds the packlet of each chunk in its index, and then lists `packlets/` to see that each of these is there. It does not read the chunks. stderr names what is wrong with an entry, and up to `REFUSED_QUARANTINES_MAX` records that the daemon does not accept, with the reason and the number of all. If a record cannot be reached, the command fails, because the list would not be whole. `--json` emits `JsonList`.

The answer to `list-quarantines` has at most `QUARANTINE_PAGE_BYTES_MAX` of entries, in the order of their identifiers. The next request names the last one. Snapshots are read only for the entries of one answer. `list-quarantines` can name one quarantine, which is how the other two commands find theirs.

**Edits that are not in their workspace are named.** Whoever finds the workspace without them would think that they are lost. After every `kleya space mount`, `ws attach` and `attach --node`, and a `kleya node harness --space`, `kleya` asks for the status and says on stderr which quarantines of that host are not restored, whether this attach or an earlier one has moved the edits there. `kleya space status` says it too:

```text
space 'work' has edits in quarantine that are not restored: 'main@epoch-3'. They are in ws/.quarantine/, and not in their workspace. `kleya space quarantine list work` shows them
to bring 'main@epoch-3' back: `kleya space quarantine restore work main@epoch-3`
```

If the host does not hold the workspace, the second line begins with the command that attaches it. For a Node, both lines name the Node and say that the commands are to be run there. `Status` has them as `quarantines` while the Space is attached: up to `UNRESTORED_QUARANTINES_MAX` names, and the number of all. `status --json` has the same, and `null` if it is not known. A daemon of an earlier version does not send it. If that one has the area `quarantine` in its status, `kleya` gives the commands without a name.

A quarantine counts as restored once a restore on the same host, to any workspace, has ended with exit `0` and without `--dry-run`. The daemon notes that in the local store. If it crashes before that, the quarantine goes on being named, and another restore makes no second copy.

**`quarantine restore`** brings edits back to a workspace that this host holds, by default the one that the quarantine is of. It prints one row for each edited file, up to `RESTORED_PATHS_BYTES_MAX` of them, those that need a look first, and then the numbers of all:

| Outcome | Meaning |
|---|---|
| `missing` | The content is neither in the bucket nor on a host that is online |
| `beside` | The workspace has something else there, which stays. The file is beside it, under the name in the third column |
| `kept` | The host had deleted the file, and the workspace keeps it |
| `written` | The file is at its path |

`--dry-run` flushes the workspace, decides in the same way and changes no file. `--json` emits `JsonData`. The command exits `74`, after printing the result, if the restored files could not be stored in the bucket, if a file is `missing`, or if not all commits, branches and artifacts are shown, so that a script does not go on to delete the quarantine. It exits `75` if this host has found that another one took the workspace, and `3` if it does not hold it.

**`quarantine delete`** deletes one quarantine, here and in the bucket. It asks first. The question names the quarantine, the Space, the workspace, the epoch, the host, and the number of files, edits and bytes that are lost. It defaults to no; declining, or having no terminal without `--yes`, exits `10` and changes nothing. With `--yes` nobody is told that commits, branches, tags or artifacts are lost. The command is then [refused](05-loopback-nfs-and-recovery.md#restoring-and-deleting-a-quarantine) with exit `2` if this host has some of them nowhere else, unless `--discard-commits` is given too. After a confirmed question it sends `discard_commits` itself.

**Progress of a restore.** The answer to `restore-quarantine` comes at the end. Meanwhile `kleya` asks every second, on another connection, with `restore-progress` (`id` and `workspace`), which is answered at once: `state` is `reading` until it is known what the workspace needs, `copying` with `done_bytes` of `total_bytes`, and `storing` once the files have their names. `total_bytes` can grow if programs change files meanwhile. If no such restore is running, the answer is `not-found`. `kleya` prints a line on stderr when copying and storing begin, and otherwise every `STORE_MOVE_PROGRESS_SECONDS`, also with `--json`. A restore that takes less than a second prints none. No failure of these requests changes the result, and a daemon of an earlier version, which does not know them, is not asked again.

`restore-quarantine` and `delete-quarantine` name the snapshot that the list has shown. If the record names another one by now, they change nothing. An interrupt ends only the wait of a command with exit `130`, and says that the daemon can still finish.

| Request | Grant |
|---|---|
| `list-quarantines`, `restore-progress` | Any |
| `restore-quarantine` | One that may write the workspace that gets the files. It may read every quarantine, as it may read every snapshot |
| `delete-quarantine` of this host | One that may write the workspace |
| `delete-quarantine` of another host | One for the whole Space |

---

## Local copies

What a [local copy](08-local-copy.md) changes for each command. The help does not show `--copy`, and a copy is for tests [so far](08-local-copy.md#assumptions-and-open-questions):

| Command | On a copy |
|---|---|
| `mount --copy` | Needs `--ws`, and signs a grant for that workspace only. It shows the progress on stderr and prints `copied space '<name>' to <path>` when the files are there. An interrupt ends only the wait, with exit `130`. If copying fails, it exits `74` with the reason. After a crash, it [goes on with the copy](08-local-copy.md#restarts) that was left |
| `attach --node --copy` | The same, with a grant for the workspaces in `--ws`. `--mountpoint` names the directory. `--shared-write` and `--no-mount` are refused (`2`) |
| `mount`, `attach` without `--copy` | Refused with exit `2` while the Space is a copy, or files of one are left |
| `status` | A line `copy path=<path> state=<state> copying=<workspaces> failed=<workspaces> files=<n> bytes=<n> last_pass=<time> pass_ms=<n> problems=<n> last_error=<error>`, and one line `copy-problem reason=<reason> path=<path>` for each that is named. Without a daemon, `state=left` and the path come from `copy.json`. `--json` has them as `copy` ([`LocalCopyStatus`](canonical-types.schema.json)). `mounted` is false |
| `ws attach` | Copies one more workspace in, and ends when it is there. The workspace must be one of the grant. One that another host has taken is [copied in anew](08-local-copy.md#when-another-host-takes-the-workspace) |
| `ws flush` | Runs a pass and flushes, with [this promise](08-local-copy.md#what-ws-flush-promises) |
| `ws release`, `unmount`, `daemon stop` | [End the copy](08-local-copy.md#the-end), or that of the workspace, and delete its files |
| `store move` | Refused with exit `2` while the Space is a copy, with the [commands](08-local-copy.md#restarts) that move the store |
| `unmount --discard` | Deletes the files too. The question says so and names the directory |
| `ws list`, `verify-commit`, `sign-commit`, `creds`, `artifact list`, `quarantine list`, `quarantine delete` | The same |
| `exec` | Is watched in the same way |
| `artifact publish`, `artifact get`, `quarantine restore`, `scratch` | Exit `2` and say that they need a host with a mount |
| `gc`, `recover`, `members`, `revoke`, `rotate-keys` | Do not use a mount |

`kleya` sends `copy` in `attach-grant` only if it is true, and only to a daemon whose `EnrollInfo` has `mount_support`. An earlier one does not know the field, so `--copy` then fails with `ConfigInvalid` and names the command that updates it.

---

## Daemon lifecycle and unmounted worker mode

- **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (`kleya-spaced serve --space <name>`, or `kleya-spaced@<space>.service` on Linux Nodes, which [`kleyad` starts](../../core/specs/04-supervision-and-updates.md#rights-to-control-units)) acquiring a non-blocking exclusive `0600` flock on `<state_dir>/<space>/lock` (`<state_dir>` is `~/.config/kleya/spaces`, and without `HOME` an error; `/var/lib/kleya/spaces` with `--system-node`, or `--state-dir`, which is for tests; the [place of the store](05-loopback-nfs-and-recovery.md#place-of-the-local-store) is recorded in it) before opening the owner-only NFSv3 endpoint described in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#mount-access-control) when a mountpoint is requested, and `<run>/caps/spaces/<space>.sock` (`0600`, bounded to 64 concurrent IPC connections), and registering `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`), while a background expiry watcher immediately zeroizes `AttachSubkeys`, active credentials, commit-signing keys, and the ML-KEM-768 key pair (which it replaces) when `SpaceGrant.expires_at` passes, then unmounts and suspends the Space as described in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry). The grant gives the key for the encrypted [local store](05-loopback-nfs-and-recovery.md#retained-local-store) (`redb` database, NVMe cache and upper store), which the daemon then opens if it was retained and creates otherwise. Running `kleya space mount` (or `kleya space attach --node`) again resumes a suspended Space with its unflushed edits, also in a new daemon. `Status` reports `mounted = false` while a Space that has a mountpoint is not mounted, and `store_retained = true` while the Space is not attached. `durability` is missing only if the daemon has not had a key for the store since it started. The watcher also reads the access record every `ACCESS_POLL_SECONDS` and suspends the Space in the same way when it ends the grant.
- **Registration under the route key.** Before its first grant, the daemon is registered under a random route key. With a grant it registers again under that of the Space, and `kleyad` does not list it from the end of the first registration to the second. The answer to `AttachGrant` therefore waits until the daemon is registered again, for at most `REGISTRATION_AGAIN_TIMEOUT` (2 s). Otherwise the next command for that Node could hear that the Space is not attached, and sign a new grant instead of keeping the one that it has. A daemon that was not registered before does not wait.
- **Start after an unmount.** The answer to `Unmount` comes before the daemon has ended. Before it sends that answer, the daemon leaves `kleyad` for good and removes its control socket, so neither a command that starts after the unmount nor a request from another host reaches it. A `kleyad` that does not answer is not waited for longer than `KLEYAD_FAREWELL_TIMEOUT` (2 s), and drops the registration when the daemon ends. A registration that is under way is given up after `REGISTRATION_END_TIMEOUT` (1 s), so that a `kleyad` that hangs cannot keep the daemon from ending. The daemon has the lock for a moment longer. A daemon that finds the lock taken ends with `conflict`. `kleya` therefore watches the daemon that it starts, and starts another one every 200 ms until one has the lock or an answer comes from a daemon that something else has started, all within 5 s. The lock alone decides who serves the Space, so two daemons never do, and an earlier `kleya-spaced` can be the one that ends. If a daemon ends for any other reason, nothing is repeated: the command fails at once with the last line that the daemon has written, `kleya-spaced for '<name>' cannot start: <reason>` (without a reason of its own, the first line that it has written and its exit status), and exits `2` if the daemon did and `74` otherwise. If the lock stays taken, the error after 5 s says that (`74`). Ctrl-C ends the wait. While the unmount itself is still under way, the daemon refuses to use the Space with `DAEMON_STOPPING_REASON`. `kleya space mount` and `kleya space store move` then say so once and ask again every 100 ms for at most `SPACED_STOP_TIMEOUT` (30 s), until the next daemon answers, or the same one because the unmount has failed. The next daemon has other keys, so a grant that arrived too late is made again for it. `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` do the same with a Node, also in the moment in which its `kleyad` still lists a daemon that has ended, and have the Node start the next one. `kleyad` [does the same](../../core/specs/04-supervision-and-updates.md#rights-to-control-units) with units.
- **Environment.** `kleya` gives the daemon only [the variables that it needs](../../11-credentials-and-sso.md#environment-of-a-daemon). The daemon then [cleans its `PATH`](../../core/specs/04-supervision-and-updates.md#programs-that-a-daemon-starts-by-name).
- **Memory on Linux.** glibc keeps freed memory in up to 8 arenas for each processor. So the unit of a Node and `kleya space mount` start `kleya-spaced` with `MALLOC_ARENA_MAX=4` (`SPACE_MALLOC_ARENAS_MAX`), unless the user of `mount` has set the variable. Measured on 2026-12-25 with 32 processors, ten hosts and a full checkout of 100,000 files on each: the largest daemon had 1.2 to 1.4 GB, instead of 5 to 6 GB without the limit, and flushes took as long.
- **Short-lived unmounted S3 worker mode (`kleya-spaced worker`):** `kleya space init`, `kleya space gc`, unmounted `kleya space verify-commit`, `kleya space recover`, `kleya space members`, `kleya space revoke`, and `kleya space rotate-keys`, and every command that signs a grant, spawn `kleya-spaced worker` (closing inherited descriptors above stderr), write one `WorkerRequest` JSON document (`<= 1 MiB`, read into `Zeroizing` memory; non-dry-run `gc` carries a root-signed `WorkerLockAuthority`, valid for `GC_GRANT_TTL_SECONDS`, with which the worker holds and renews `refs/git_lock.sealed` from before the scan until after the last deletion) to stdin, and read one `WorkerResponse` JSON document from stdout so `kleya` CLI never links `aws-sdk-s3` or `redb`. `init` sends two requests: `init-check`, which changes nothing and answers `init-state`, and `init`, which stores the manifest. `gc`, `verify-commit` and `recover` first read and verify `manifest.sealed`, because its `store_copies` decide how storage times are judged. Before that they read `access.signed`, and answer `access-changed` if the keys in the request are not of that record (see [Revoking access and rotating keys](#revoking-access-and-rotating-keys)). If they later meet an object with a `key_id` that this record neither has nor replaces, they read the record again. If a newer one is there and the worker has changed nothing yet, it gives the same answer. If it has already stored or deleted something, it stops with the error of its command. Without a newer record, the object fails like any that cannot be opened. A repair that starts again asks its question again. Without a manifest there are no copy windows, and `recover` without `--ws` exits `2`. `recover` passes a manifest already signed by the root key, or a `WorkerLockAuthority` whose grant is limited to the one workspace. The root key never reaches the worker. The worker finds `lease-marks.json` in the default state directory for the current user, so it does not see the marks of a daemon started with `--state-dir` or `--system-node`. The `gc-report` response lists the unreferenced objects older than `GC_RETENTION_SECONDS`, the number deleted, and in `retained_recent` the number of newer snapshots and packlets, which this run did not consider. `expired_claims` is the number of claim records that no longer count and are older than `CLAIM_RETENTION_SECONDS`. A `gc` that stops early returns an error that states how many objects it had deleted.
- **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` (and `kleya space daemon stop`) runs the steps of [Teardown and grant expiry](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) in order: write back and unmount the OS mountpoint, close the NFSv3 endpoint, flush dirty snapshots and packlets to S3 in causal `.spack` -> `.snap` -> `WorkspaceLease` order, release active workspace leases and delete `peers/<endpoint_mac>.sealed`, zeroize in-memory keys, and delete the local store or retain it if anything in it exists on this host only. It then sends `BusRequest::UnregisterCapability` to `kleyad` and stops `kleya-spaced`. `--offline` skips the flush and the release. The answer is `Unmounted`, with `store_retained` and the `durability` of what was left. `kleya terminate` sends the same request, without `--force`, to each Space on the Node, and asks before it goes on if one does not confirm it (see [Terminate](../../06-launch-and-connect.md#terminate)). `kleya cap disable spaces` sends it to each local Space and stops with the error of the first one that fails, which stays registered. If a flush cannot be confirmed, unmount fails with `FlushIncomplete` and the Space stays attached with its leases and local data, unless `--force` is given. Upgrading `kleya-spaced` on disk never kills active mounts (`stage-only`); operators adopt a newly staged binary by running `kleya space unmount` (or `kleya space daemon stop`) followed by `kleya space mount`.

---

## Recovery

`kleya space recover` repairs what the rules in ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) refuse. It uses the root key and `kleya-spaced worker`, so the Space need not be mounted. A repair asks for confirmation, which defaults to no; declining, or having no terminal, exits `10`.

**`kleya space recover <name> --lost-record`** is described in [Replacing a lost access record](#replacing-a-lost-access-record).

**`kleya space recover <name>`** checks every record in the table of ["Authority of stored records"](03-sparse-storage-and-s3.md#authority-of-stored-records) against rules 1 to 5, and compares leases and roots with this host's marks, and leases also with those that the access record keeps; a workspace that has a mark and no lease fails. It prints the object key and reason for each failure, up to `RECOVER_FAILURES_MAX` of them and `RECOVER_FAILURE_KEYS_BYTES_MAX` bytes of keys, and the total. The key of a lease holds only a keyed hash, so the worker names its workspace on stderr if the lease can still be opened. Whether a grant is still live does not matter here: the `PeerPresence` that a terminated Node left behind passes if it was written while its grant was live, and not after a revocation. For a record that passes, it also checks the snapshot that the record names. A `WorkspaceLease` or `SliceRoot` fails as `incomplete` unless that snapshot is [complete](03-sparse-storage-and-s3.md#snapshot-commit-and-garbage-collection), and a `QuarantineRecord` fails if one of the `.snap` objects of its snapshot is missing. It does not check `refs/claims/`, `refs/git_lock.sealed` or `grants/current.sealed`. It changes nothing. It exits `0` if every record passes and `1` if any fails.

**`kleya space recover <name> --copied`** accepts a bucket whose objects were copied from another. The worker proposes one `StoreCopyWindow` that covers the storage times of all records failing only because of time. Completeness is not checked here, so a damaged snapshot does not hold up the rest of the bucket. A record dated more than `RECORD_TIME_SKEW_SECONDS` after its storage time also fails because of time, but no window can cover it. `kleya` shows the window and the number of records, signs a manifest with the window added, and the worker checks every record again under it. If all pass, the worker replaces `manifest.sealed` with `If-Match` and the command exits `0`; otherwise it changes nothing, lists the failures and exits `1`. A window longer than `STORE_COPY_WINDOW_SECONDS_MAX`, or a seventeenth window, is refused. If no record fails because of time, there is no window to add: `kleya` asks nothing, changes nothing, and exits as the plain check does.

A window makes the records inside it depend on their own timestamps again, so what goes into the new bucket matters:

1. Stop all writers. Run `kleya space recover <name>` on the old bucket. Repair each lease that it reports with `--ws` and the roots with `--shared`, and delete every other object that it reports.
2. Create the new bucket with no access for former members, copy the objects, and point `SpaceConfig` at it. Copy everything outside `snapshots/` and `packlets/` with single-request copies, not multipart ones. `access.signed` and the objects under `access-held/` are copied like any other and are not judged by their storage time.
3. Run `kleya space recover <name> --copied`, then attach the Space again on each host. A daemon reads the manifest when it receives a grant.

S3 replication keeps the original times and needs no recovery. Restoring an earlier object version by copying it is a copy.

**`kleya space recover <name> --ws <ws>`** repairs one workspace whose stored lease fails. A lease fails when it is missing or unverifiable, does not pass a mark, or names a snapshot that is not complete. If the lease passes, nothing is changed and the command exits `0`, so running it twice is safe.

The marks are this host's, the one that the access record keeps for a workspace of a revoked member, and the one given with `--mark`. Below, the mark is the newest of them. If the newest differ only in the snapshot, the one given comes first and then this host's. If another host refused the lease, such as a Node without the root key, pass the mark from its error message.

The worker first makes a plan and changes nothing. It takes the first complete snapshot in this order:

1. The snapshot given with `--mark`, or without that option the marked one. This candidate is left out if the lease passes every rule except completeness, because the lease then passes every mark, and an old mark must not lead back past newer work. A mark given with `--mark` is used here even if this host has a newer one, because the operator chose it. If its snapshot cannot be used, the other marks that are newer than an acceptable stored lease follow, newest first.
2. The snapshot of the stored lease, if the lease passes every rule except the marks.
3. Another stored snapshot of the workspace, highest `epoch` first, then latest `created_at`, then highest digest. Its header must verify with a writer grant for the workspace that was live at `created_at`, and the store must have received it no earlier than `RECORD_TIME_SKEW_SECONDS` before `created_at` and no later than `FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS` after it. The later limit does not apply to an object stored within a `StoreCopyWindow` of the manifest. No accepted lease vouches for such a snapshot, so the question names its writer. The empty workspace is chosen only under items 1 and 2, or with `--accept-loss` if nothing can be read. In the order of this item it comes after every stored snapshot.

If a complete snapshot comes before the chosen one in the order of item 3, the plan also names the first of them, and the question says that a newer complete snapshot exists, with its epoch, time and writer and the `--mark` value that selects it. That mark names the snapshot and is made newer than all others: its `epoch` is one below that of the new lease described below, and its `updated_at` is the later of the snapshot's `created_at` and one second after the latest `updated_at` of the marks and of the stored lease, if that lease passes every rule except the marks and completeness. A flush that stopped before its lease update leaves such a snapshot, and so does a mark that is out of date. The command therefore never goes back past a newer complete snapshot without saying so.

`kleya` prints the reason the lease fails and the plan, then asks. The question defaults to no; declining, or having no terminal, exits `10`:

```text
lease of workspace 'agent-1' fails: incomplete
2 files are lost from its snapshot of 2026-12-20 14:02 UTC (epoch 7):
  repo/src/main.rs
  repo/data/input.bin
recover workspace 'agent-1' in Space 'work' from the snapshot of 2026-12-20 09:15 UTC (epoch 6, written by 3f9c…e1)? Later changes are not kept. [y/N]
```

With a newer complete snapshot, these lines come before the question:

```text
a newer complete snapshot exists: 2026-12-20 11:40 UTC (epoch 7, written by 3f9c…e1)
  to use it, answer no and add --mark 7:1797775325:<root_snapshot>
```

If the chosen snapshot is the empty workspace, the question says that the workspace will be empty, in place of a time, epoch and writer.

The question has no time limit; Ctrl-C ends it like a no. Until the repair is written nothing may name the chosen snapshot, so a `gc` can delete it while the operator decides. After a yes, the worker therefore takes `refs/git_lock.sealed`, renews it as `gc` does, and makes the plan again:

| Result under the lock | What the worker does |
|---|---|
| The stored lease passes now | Leaves it alone; the command exits `0` |
| The same stored lease, chosen snapshot, newer complete snapshot (or none) and lost files as in the plan that was confirmed | Writes the new lease |
| Anything else | Changes nothing; the command fails with `Io` (74), says what changed, and can be repeated |

The new lease has no holder, names the chosen snapshot and is written with a condition on the object that the plan found. Its `epoch` is one above the highest of the mark, the stored lease if it passes every rule except the marks and completeness, the header of the chosen snapshot, if it has one, and the header of the newer complete snapshot that the plan names. After the write, the worker reads the lease back and checks once more that its snapshot is complete, because a collection that was paused past the end of its lock may still have had a delete request under way. Only then does the command report success. If this last check fails or cannot be made, the command fails with `Io` (74) and says that the lease was replaced and that the repair must be repeated. The result states the epoch, which snapshot was used and how many files were left out.

The next `kleya space gc` deletes the replaced snapshot if it was uploaded more than `GC_RETENTION_SECONDS` ago, so copy out what is still wanted before running it.

**`kleya space recover <name> --shared`** repairs the `union-cas` and `coord` roots, both in one run. A root fails for the same reasons as a lease. If both pass, nothing is changed and the command exits `0`. A mounted host with an unlimited grant, a mark and the data [repairs a root by itself](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) and loses less, so mount such a host first if there is one.

The procedure is that of `--ws`: a plan, a question that defaults to no, the same plan made again under `refs/git_lock.sealed`, one write for each root with a condition on the object that the plan found, and a check afterwards. It differs in these points:

- **Candidates.** For each failing root they are the marked snapshot, the one that the stored root names, and then every other stored snapshot of the slice, highest `seq` first, then latest `created_at`, then highest digest. The header must verify with an unlimited writer grant, under the same time limits. A snapshot is complete only with all its [parts](03-sparse-storage-and-s3.md#shared-slice-publication). `--mark <slice>:<seq>:<updated_at>:<root_snapshot>` can be given once for each slice.
- **Without a mark.** The command also runs if neither this host nor `--mark` has a mark for a slice, because the snapshots carry their `seq`. The plan then says that a newer root may have existed.
- **Both slices together.** Refs in `coord` need objects in `union-cas`. If the chosen `union-cas` snapshot is older than another one that is known, only `coord` snapshots created before the oldest of those newer ones are candidates, also if the stored `coord` root passes. That root then fails as `older-objects`. If no such `coord` snapshot is left, `--accept-loss` takes the first readable one, because a ref without its objects is only reported, while an empty slice has lost every ref.
- **The new roots.** `coord` is written before `union-cas`. If the command stops between the two, `union-cas` still fails and the next run repairs it. In the other order both roots could pass although the refs are ahead of the objects. The `seq` of a new root is one above the highest of the mark, the stored root if it passes every rule except the marks and completeness, and the snapshots considered. It sets `repaired_seq`.
- **What is lost.** The lists have the lost files by their path in the mount, and the number of lost parts, whose files nobody can name. With `--accept-loss` they are left out, and a slice without a readable snapshot becomes empty. Each host then reports the refs whose objects are gone and does not apply them. Contributions are not affected, because workspace snapshots hold them.

```text
root 'union-cas' fails: incomplete
2 files are lost from a snapshot of it:
  artifacts/report.pdf
  repo/.git/objects/5b/1f0c…
the new root 'union-cas' would name the snapshot of 2026-12-20 09:15 UTC (seq 41, written by 3f9c…e1)
recover the shared data of Space 'work'? Changes that these snapshots lack are not kept. [y/N]
```

If a slice has no complete snapshot and `--accept-loss` is not given, nothing is changed and the command exits `1`. A host that is mounted during a repair loses nothing: it publishes again what it has and the new roots lack.

**When files are lost.** Whenever a newer snapshot than the chosen one can be read but is not complete, the plan lists every file in it that has a chunk in no stored packlet. The same list is given when no snapshot is complete; the command then changes nothing and exits `1`. Files of the contribution are listed by their path in the mount, such as `repo/.git/objects/…`. If a [part](03-sparse-storage-and-s3.md#snapshots-in-parts) of the contribution is lost, nobody can name its files, and the plan has the number of such parts beside the list. A part that has a path of another one counts as lost as well. The list stops at `RECOVER_LOST_FILES_MAX` files or `RECOVER_LOST_BYTES_MAX` and always gives the total. A host that still has the workspace may hold the missing files in its local store, so copy them out there first. With `--accept-loss`, the plan takes the first candidate whose `.snap` object and `files_part` can be read and agree on the files of the workspace, complete or not, and leaves out its lost files and parts. After the plan has been confirmed and made again under the lock, the worker uploads what remains as a new snapshot with new parts, which refers to the packlets that already hold its chunks, and the new lease names it. If no candidate can be read, the plan is an empty workspace. In both cases the question gives the number of files and parts, or says that the workspace will be empty. `--accept-loss` never skips the question.

**What counts as missing.** An object is missing only if a listing omits it and a request for its key returns "not found". A packlet does not hold its chunks if its header fails to decrypt or verify on two reads, or if its size is not the one its header implies. Any other failure, such as a timeout, a refusal or a partial listing, stops the command with `Io` (74) and changes nothing. The plan made under the lock looks for every missing object again, so a lease whose objects have reappeared stays.

**What the check costs.** The worker reads the `.snap` objects of each candidate, lists `packlets/` once, and reads the header of each packlet with two range requests, `RECOVER_READS_MAX` at a time. For 1 TiB in packlets of 8 MiB that is about 131,000 packlets and 262,000 requests. A repair does this three times: for the plan, under the lock, and after the write. It holds the chunk digests of the candidates in memory, not those of the whole store, and downloads no file content. The check therefore proves that a packlet of the right size holds each chunk, not that every stored byte is intact; content is verified when it is read.

If there is neither a mark nor a stored lease that passes the other rules, nothing shows which epoch the workspace had reached, and the command exits `2`. Run it before the next `kleya space gc`, which may delete a snapshot that only the mark names. If the workspace moved on without this host or the given mark knowing, the epoch can still be too low. The host that knows better refuses it, and the command is repeated with that host's mark. A daemon that still holds the workspace is then fenced in the usual way and keeps its edits in quarantine. If the command is interrupted before the lease is written, the stored lease is unchanged, and a later `gc` removes any object already uploaded.

The worker answers each request as follows. A request that cannot be carried out returns `error`, as for every worker command.

| `WorkerRequest` | `WorkerResponse` |
|---|---|
| `recover-check` | `recover-report` |
| `recover-copied` | `ok` once the manifest is replaced; `recover-report` if any record still fails |
| `recover-roots` with `apply` null | `recover-roots-plan` with a plan for each root to replace; `ok` if both pass |
| `recover-roots` with the digest of the confirmed plans in `apply` | `roots-recovered` once the roots are written and checked; `ok` if both pass after all; `error` with code `io` if the plans no longer hold or the check after the write fails |
| `recover-lease` with `apply` null | `recover-plan`; `ok` if the stored lease already passes |
| `recover-lease` with the confirmed plan in `apply` | `lease-recovered` once a lease is written and checked; `ok` if the stored lease passes after all; `error` with code `io` if the plan no longer holds or the check after the write fails |

---

## Revoking access and rotating keys

These commands need the root key, so only someone who can unlock the Space's `KeyEnvelope` can run them. They use `kleya-spaced worker`, and the Space need not be mounted.

**`kleya space members <name>`** lists the live members, at most `ACCESS_MEMBERS_MAX` and then the total: endpoint ID, paired Node if this host has one, role, workspaces (`shared-write` for a writer that is not limited to any), expiry, whether it has the current keys, and the build and format of its `kleya-spaced`. If that format is lower than [the one of the Space](03-sparse-storage-and-s3.md#format-of-the-shared-data), the line ends with `outdated`. A host from before format 2 shows `build=- format=1`, and so does one without a presence. It does not notice that it is outdated, so update it or [end its access](#revoking-access-and-rotating-keys). A member is found by the live grant in its `PeerPresence` or in a lease that it holds. A host that unmounted cleanly is not listed. With `--json`, stdout carries a `CliEnvelope` whose items are `SpaceMember`. If a record that may belong to a live member could not be read, stderr names it with the reason (`unreadable` or `unknown-key`, see below) and the command exits `1`.

**`kleya space revoke <name>`** ends all grants of one member. `--node` takes the endpoint from the `HostBinding`, whether `paired` or `revoked`. `--member` takes any endpoint ID, listed or not. `kleya node revoke` can do the same for all Spaces of a Node (see [Spaces of the Node](../../cli/specs/01-command-tree.md#spaces-of-the-node)). **`kleya space rotate-keys <name>`** does the same without naming a member. It is for the case where a grant has expired and the former member may still read the bucket.

```text
revoke 3f9c…e1 (node 'dev') from Space 'work' and change its keys? Edits it has not stored will not be accepted. [y/N]
change the keys of Space 'work'? [y/N]
```

The prompt goes to stderr, prints the endpoint ID in full and defaults to no. `--yes` skips it. Everything the command acts on is read after the answer, so the time an operator takes to decide does not matter. Then:

| Step | If it stops here |
|---|---|
| 1. **Read** the access record and its ETag, the held records, the live members, the leases and, last, the store's time. If the newest record is not the local copy, save it and read again with its keys. If records are in conflict, go on with all of them (see below). Stop if a live member could not get keys (see below) | Nothing has changed, except that the local copy may be newer |
| 2. **Sign** the next record, with a new `key_id` and a `replaces` list that ends with every record just read. `revoked_at` is the time from step 1. Every live member except the revoked one gets a delivery. `details` gets a mark of each lease that the revoked member holds, and the entries that are still needed | Nothing has changed. The record exists only in memory |
| 3. **Check and store.** The worker reads the access record, the presence records and the leases again. If the record is no longer the one from step 1, or a live member without a delivery has appeared, it writes nothing, and the command starts again from step 1, up to `ACCESS_ATTEMPTS_MAX` times in all. Otherwise it stores the record with `If-Match`, or `If-None-Match: "*"` for the first, within `RECORD_PUT_TIMEOUT_SECONDS` | Either the old record is in force or the new one is, whole |
| 4. **Look again and release.** The worker looks once more for live members without a delivery, and reports one that has attached since step 3 as `not-in-record`. If the stored record is still this one, it releases each workspace whose lease passes the rules and the marks and names a holder whose grant the record ends: a lease with no holder, the next `epoch` and the same snapshot, written with `If-Match` | The workspace needs `--takeover`, as after any lost host. The next `revoke` or `rotate-keys` releases it. If another operator's newer record is already there, that operator's command does |
| 5. **Save** the record as `<name>.access` beside `SpaceConfig` | The store has the record. The next command finds that it is newer and saves it |
| 6. **Tell** the local daemon and every `paired` Node at once with `RefreshAccess`, for at most `ACCESS_NOTICE_TIMEOUT_SECONDS` | Hosts notice at their next write or poll |

**Records in conflict.** Every command with the root key takes its local copy, the stored record and the records under `access-held/`, and sets aside each one that another of them replaces. The rule for a host's copy also holds for `<name>.access`: only a missing file means that there is no local copy, and one that cannot be used stops the command with exit `2` before anything is changed. The message names the file and says to follow **A damaged local copy** before deleting it.

| What is left | What the command does |
|---|---|
| One record, and the store has it | Saves it as the local copy if it is not that already |
| One record, and the store has an older one, none, or one that does not verify | Stores it again, on the condition of what was found, and saves it. If that write fails, the command fails with `Io` (74) |
| Several records | Stores its own copy under `access-held/` unless the store has it. `revoke` and `rotate-keys` go on and publish one record that replaces up to `ACCESS_BRANCHES_MAX` of them, always including the stored one and the local copy. Every other command changes nothing else, exits `2` and names `kleya space rotate-keys` |

The record that ends a conflict has the revocations of all the records it replaces and the last good leases of all of them (for one workspace, the newest mark). From step 1 on, grants and leases are judged by the revocations of all of them together. A member that one record revokes and that got its grant under another, which lacks the revocation, therefore has no access and gets no delivery. stderr names it and says that it must be attached again if it should have access. A member that was attached again under a record with every revocation of it stays live, and what it has stored counts.

**A damaged local copy.** Once `<name>.access` is deleted, this machine accepts what the store shows. Before that, let everyone who may have a newer record put it back:

1. On every other machine with the root key, run `kleya space members <name>`.
2. Leave the Space attached on every host that has it, with access to the store, and wait two minutes. Each host reads the access record in that time and stores its own again if the store has an older one, or under `access-held/` if the two are in conflict.
3. Delete the file and run `kleya space members <name>`. If it reports a conflict, run `kleya space rotate-keys <name>` and then `members` again. If it reports an object as `unknown-key`, a newer record existed and nobody has put it back. [Replace the lost record](#replacing-a-lost-access-record) then, which also takes the place of step 4.
4. Run `kleya space revoke <name> --member <endpoint_id>` for each member that is listed and should have no access. If there was no other machine in step 1 and no attached host in step 2, or step 3 has shown that a record is missing, do it for every member that was ever revoked and not attached again since, whether it is listed or not. If `revoke` stops because of an object reported as `unknown-key`, add `--allow-undelivered`, and afterwards attach again each host that it names.

These steps cannot show that a revocation is missing. Each machine and host puts back only what it has seen itself, and a revocation that none of them has seen leaves no trace unless something was stored under the keys of its record. `kleya space members` does not list a member without a presence or lease, although its grant may count again. If the owner is not sure that one of them had seen the last revocation, only their own record of whom they removed can tell. Revoking a member that is already revoked does no harm.

A held object that does not verify, or whose name is not the `key_id` in it, is ignored with a warning. If there are more than `ACCESS_HELD_MAX` whose names the newest records do not list, the command reads the first `ACCESS_HELD_MAX` of them, exits `2`, and gives the total and the keys of those that do not verify, so that the owner can delete them and none is passed over in silence.

**Every live member gets keys, or nothing is published.** A presence is ignored if its grant verifies and has expired or been ended, and so is everything stored under the revoked member's own presence key. If the store fails while presences or leases are read, the command exits `74` and has changed nothing. If one of the following is true, step 1 stops with exit `2`, changes nothing and prints each object key, with the paired Node that it belongs to if this host has one:

| Reason | Meaning | What to do |
|---|---|---|
| `unreadable` | A presence or lease cannot be opened or verified, breaks a rule although its grant is live, or has an ML-KEM-768 key that cannot be used | Attach that host again, or delete the object if no host uses it |
| `unknown-key` | A presence or lease names a `key_id` that no known record has, so an access record is missing | Repeat after two minutes: a host that has the missing record stores it at its next poll. If nobody has it any more, [replace it](#replacing-a-lost-access-record) |
| `no-presence` | A lease names a live member that has no presence | Attach that host again, or unmount the Space there |
| `over-limit` | There are more than `ACCESS_MEMBERS_MAX` live members | Unmount the Space on hosts that no longer need it |

`--allow-undelivered` publishes in spite of them, so that a damaged record cannot hold up an urgent revocation. Those hosts fail their writes with `KeysNotDelivered` until they are attached again, and the command exits `1`. If a record was missing, the new one is in conflict with it. No host that has the missing record accepts the new one, and the next command ends the conflict.

**An unknown result.** If the reply to the write is lost, or the store refuses the write, the worker reads the record back and compares signatures. It reports that another record came first only if it has seen one that does not include its own. If it cannot read the store, finds no valid record there, or its record was in force until another replaced it, it reports a storage error. If it does so or ends without a reply, `kleya` runs step 1 again with its old copy. It never passes the new record as the local copy before the store is known to hold it, because the worker puts a newer local copy back into the store. If the new record is there, or a record that replaces it, it is in force and the command exits `1` and asks to be repeated for the steps that are left. Otherwise it exits `74`; the write may still arrive, and a repeated command deals with either case.

**Repeating the command** is always safe. It publishes one more record, delivers keys to every live member again and finishes what is left. A lease that fails rule 5, because the member replaced it after `revoked_at`, is not released. Each run of either command reports every workspace whose stored lease does not pass and that is in `details` or names a revoked holder:

- **In `details`:** the message gives the command that repairs it, `kleya space recover <name> --ws <ws>`. The mark comes from `details`.
- **Not in `details`,** because the member attached it only after step 1 had read the leases: the message says that no last good lease is known. If another host has used the workspace, repair it with `--mark` and the value that this host prints. If it was new, the message gives the object key of the lease. Deleting that object frees the name, and nothing that a remaining member stored is lost.

If the member held more than `ACCESS_LEASES_MAX` workspaces, stderr prints the `--mark` values of the rest before step 3.

```text
revoked 3f9c…e1 from Space 'work' (key generation 3)
released workspace 'agent-1'
new keys for 2 members
```

The generation shown is the number of entries in `replaces` plus one. The last line counts deliveries. stderr adds what remains to be done: remove the member's bucket credentials or role, replace session credentials that it received, and attach again each live member that has no delivery.

| Outcome | Exit |
|---|---|
| In force, every workspace that a revoked member held is released, none in `details` needs `recover`, the local copy is saved, no step listed a live member that could not get keys, the look after the write found a delivery for every live member that the store shows, and every host that answered in step 6 has accepted the record and its keys | `0` |
| In force, but a workspace was not released or needs repair, a live member could not get keys in any step, also if its presence has gone since, a host that answered in step 6 has a conflicting record or lacks the keys, records are still in conflict because there were more than one command can replace, the look after the write failed, the local copy could not be saved, or SIGINT or a lost worker ended the remaining steps. stdout says that the change is in force and stderr names each item | `1` |
| Unknown Space or Node, a Node without an endpoint, no access to the root key, a local copy of the access record that cannot be used, a live member that could not get keys, too many held records, or `KEY_GENERATIONS_MAX` reached, after which the files must be copied to a new Space | `2` (`ConfigInvalid`) |
| Declined, or no terminal and no `--yes` | `10` (`UserAborted`) |
| The store failed before the record was in force, its state is unknown, or another change came first `ACCESS_ATTEMPTS_MAX` times. The message says which, and to repeat the command | `74` (`Io`) |
| SIGINT before the record is stored. During step 3 `kleya` waits for the worker's reply. If the record was stored, it saves the local copy and the row for `1` applies | `130` |

Hosts that could not be told in step 6 are named on stderr and do not change the exit code. If a host answers that it has a conflicting record, that record is under `access-held/` by then. stderr says that this machine had not seen it, and to run `kleya space rotate-keys`.

**Several machines with the root key.** Each command that signs a grant or uses domain keys first reads the access record and compares it with the local copy. A machine that is behind therefore catches up in step 1, and of two that publish at the same time one gets its write accepted and the other starts again from the new record. A conflict arises only if an older record was put back, or a record was withheld, in between. Until it is ended, a member that only one of the records revokes may hold the keys of the other. What a machine that has seen neither can do is described under [What this does not do](03-sparse-storage-and-s3.md#access-record-and-key-generations).

**Messages.** `SpaceIpcRequest::RefreshAccess` asks a daemon to read the access record now. It answers `ok` once it has accepted the record with the named `key_id`, or one that replaces it, and has its keys, or has suspended the Space because its grant ended. Otherwise it answers `unauthorized`, with `AccessRecordRejected` for a conflict and `KeysNotDelivered` for missing keys. A host on which the Space is not attached is skipped. The worker answers `access-read` with `access-state`, `access-search` with `access-found`, and `access-replace` with `access-replaced`.

A worker request carries the keys of one generation, and `access-read`, `access-search` and `access-replace` also `k_obj_root` of each record in conflict. `access-search` also carries `k_obj_root` of the generations that it is to test. Before anything else, each request except `init-check` and `init` reads `access.signed`. If that record is not the one the keys belong to, the worker opens nothing, changes nothing and answers `access-changed` with it. `access-read` also reads the held records, and answers `access-changed` with all records that are left if the keys do not cover exactly those. `kleya` verifies each record, applies the table above to them and to its copy, derives the keys and sends the request again. If its own copy is the newer one, it sends an `access-read` with that copy first, which puts the copy back. An `access-replace` carries the keys of the record it is to store. It gets the same answer if the stored record is not the one named by `if_match`, or if a live member has no delivery and `--allow-undelivered` does not cover it. After `ACCESS_ATTEMPTS_MAX` such answers a command exits `74`.

**Nothing is repeated after a change.** `access-changed` means that the request has stored and deleted nothing except to put a known access record back. If a worker meets a newer access record after it has stored or deleted anything else, it stops and says what it has done: `access-replace` with `access-replaced` and the workspaces left under `unreleased`, `gc` with `GcStopped` and the number of deletions, and `recover-lease` with `io`.

---

## Replacing a lost access record

If the bucket, every machine with the root key and every host have lost the newest access record, no known record lists its `key_id`, and what was stored under it does not open. The Master Key derives the keys of every generation from the `key_id` alone, and each object names the one that sealed it. **`kleya space recover <name> --lost-record`** finds those generations and publishes one record that replaces them and everything that is still known. It needs the root key and a terminal. There is no `--yes`.

The revocations in the lost record cannot be found again. **The new record therefore ends every grant that was given before it.** Every host has to be attached again, and only the owner knows which ones should be.

Before it is run, everyone who may still have the record puts it back:

1. Leave the Space attached on every host that has it, with access to the store, and wait two minutes. Run `kleya space members <name>` on every other machine with the root key.
2. Run the command with `--dry-run`. If it finds nothing lost, a holder has put the record back.
3. Unmount the Space on every host, so that its edits are stored.
4. Run the command with a `--keep` or a `--revoked` for each host that it asks about, repair each workspace that it names with `kleya space recover <name> --ws <ws>`, and attach the hosts again.

| Step | If it stops here |
|---|---|
| 1. **Ask** the local daemon and every `paired` Node with `RefreshAccess` to read the access record, and to put theirs back. One that gives no answer is named on stderr | Nothing has changed, except that a known record may be back |
| 2. **Read and join** the known records as every command with the root key does, which also puts back a newer local copy. Records in conflict are joined, unless there are more than `ACCESS_BRANCHES_MAX` | As in step 1 |
| 3. **Search.** The worker reads which `key_id` each object names, in every kind of object that has one: sealed records, `grants/current.sealed`, `.snap` and `.spack`. For the IDs that no known record lists, `kleya` derives the object keys, and the worker tries the objects of each ID until one opens. Before it reads anything it asks the store for its time; every grant will end at the last second before that | Nothing has changed |
| 4. **Show** what was found (see below). `--dry-run` ends here. If a host is undecided, the command stops with exit `2`. Otherwise it asks | Nothing has changed |
| 5. **Search again.** If the known records, the generations that open, the leases or the hosts to decide about are no longer those that were shown, show them again and ask again, up to `ACCESS_ATTEMPTS_MAX` times | Nothing has changed |
| 6. **Sign, store and release** as in steps 2 to 6 of [Revoking access and rotating keys](#revoking-access-and-rotating-keys), with the same conditions on the write. The record has no deliveries, because no grant is live under it. `replaces` ends with the found generations, the oldest first | As there. A repeated command finds nothing lost, and `kleya space rotate-keys` finishes what is left |

**What counts as a generation.** Only one of which an object opens with the keys that the Master Key gives for it. Whoever can write to the bucket can store objects that name any ID, but cannot make one open. An ID of which nothing opens is shown as `unopened`, is left out of the new record and uses up no generation. Every object of an ID is tried before it is given up, so objects that do not open cannot hide one that does. At most `ACCESS_UNLISTED_MAX` unlisted IDs are tested, the oldest first. If there are more, the command changes nothing and exits `2`, because a real one may be among the others. It lists the key of every object of the tested IDs that do not open, up to `ACCESS_UNOPENED_KEYS_BYTES_MAX` bytes of keys. The way out is to remove the bucket access of whoever stored them, to delete the listed objects and to repeat the command until the message is gone. A snapshot, packlet or record listed there opens with no key of the Space, so nothing that can be read is deleted. Objects are read `RECOVER_READS_MAX` at a time, snapshots one at a time, and each only up to the size limit of its kind.

**What is shown.** On stdout, one line for each generation, object of an unopened generation, unreadable object, lease, shared root, undecided host and host:

```text
lost generation=5c1e… objects=214 first=2026-12-20T09:15:02Z last=2026-12-22T17:40:11Z key=snapshots/ab….snap
unopened generation=ffee… objects=1 first=2026-12-22T18:02:40Z last=2026-12-22T18:02:40Z key=quarantine/cd….sealed
lease workspace=agent-1 writer=3f9c…e1 node=dev stored=2026-12-22T17:40:11Z epoch=7 snapshot=91b5… result=passes key=leases/ws-….sealed
undecided writer=8a02…7c node=- records=2 last=2026-12-19T08:30:00Z key=commits/certs/….sealed
host endpoint=3f9c…e1 node=dev
recover lost=1 unopened=1 unreadable=0 writings=1 hosts=1 undecided=1
```

`result` is `passes` or the reason why the lease will not count. It is judged as it will be under the new record, by the rules, the marks of this machine and the marks in `details` of the known records. A writer is named only if its signature and grant verify. `writer=owner` is a command on a machine with the root key: the member in the grant that it signs for itself starts with `COMMAND_MEMBER_TAG`, and no host is given a grant for such an ID. Only a lease under the key of its own workspace is described; a copy under another key is listed like one that cannot be read. At most `ACCESS_WRITINGS_MAX` leases and shared roots are listed, and of those that cannot be read, which come last, at most `RECOVER_FAILURE_KEYS_BYTES_MAX` bytes of keys. If more than `ACCESS_WRITINGS_MAX` can be read, the command stops with exit `2`.

**What former members have stored.** A member whose revocation is lost may have stored something after it, and the new record cannot tell that from what a remaining member stored. **The command therefore does nothing until the owner has decided about each host of which that is possible.** The worker reads every lease, shared root, quarantine record, operation head, claim that is held and commit certificate that will count under the new record. A host that signed one of them is undecided, unless it is shown to have had access until the end: exactly one generation is lost, and the host has stored a record or its presence under the keys of that generation, with a grant that does not name that generation as a revocation. A member that the lost record revoked never had those keys. If several generations are lost, their order cannot be proven, because whoever can write to the bucket can change the store's time of an object by copying it. Then every such host is undecided. The owner gives one of two options for each:

- **`--keep <endpoint_id>`**: the host had access whenever it stored something, so all of it counts. It gives the host no access.
- **`--revoked <endpoint_id>@<time>`** restates a lost revocation, at most `ACCESS_REMOVED_MAX` times, with the time in Unix seconds or as in `2026-12-22T17:40:11Z`. It adds an entry with that `revoked_at`, so that everything the host stored later fails as `revoked`. A time that is not before the search is refused. It can also be given for a host that the command does not ask about.

The same ID with both options is refused with exit `2`. No option covers all hosts at once. For each undecided host stderr names its newest record and both options. If a lease of that host is of an older generation although a newer one was in use for longer than `RECORD_PUT_TIMEOUT_SECONDS`, stderr says so and proposes the time when the newer one began: a member with access stores under the current keys. A workspace whose lease fails is named after the change, and `kleya space recover <name> --ws <ws>` repairs it as usual.

What is stored after the last search began was not shown to the owner. It fails as `revoked`, whoever stored it.

```text
replace the lost access records of 1 key generation of Space 'work'? Every host loses access, and its edits that are not stored, until you attach it again. What hosts have stored so far counts, except what those given with --revoked stored after their time. Whom you had revoked is not known any more. Do this only if no host and no other machine with the root key has the records any more. [y/N]
recovered 1 lost key generation of Space 'work' (key generation 4)
released workspace 'agent-1'
```

**A holder that appears later.** A host or machine whose copy is one of the replaced records accepts the new one like any newer record. If its copy is of a generation that no object named, the two are in conflict. The host then goes by the revocations of both, so its old grant has ended all the same, and `kleya space rotate-keys` ends the conflict. The lost revocations are then known again.

| Outcome | Exit |
|---|---|
| The new record is in force and nothing is left, or no generation is lost and no ID is unopened | `0` |
| With `--dry-run`, a generation is lost. Without a lost generation, an ID is unopened or a member without access still holds a workspace. In force, but a step is left, as for `revoke` | `1` |
| A host is undecided, too many unlisted IDs, too many leases, a `--revoked` time that is not before the search, more records in conflict than one can replace, no room for the found generations within `KEY_GENERATIONS_MAX` or for the entries within `ACCESS_REVOCATIONS_MAX`, and what gives `2` for `revoke` | `2` |
| Declined, or no terminal | `10` |
| The store failed, the bucket changed during each attempt, or it is unknown whether the record is in force | `74` |
| SIGINT before the record is stored | `130` |

**What this cannot do.**

- It cannot show the loss of a record under which nothing was stored. That can also be a record that followed the lost generations that were found: a host that it revoked is then not asked about. The owner has to give `--revoked` for every revocation that they remember. If a revocation may be lost and the command finds nothing, run `kleya space revoke <name> --member <endpoint_id>` for each member that should have no access.
- It cannot tell a host that a remaining member has helped with the newest keys from one that had access.
- It cannot replace the lost generations if the Space would then have more than `KEY_GENERATIONS_MAX`. What was stored under them stays unreadable.
- It does not know when a lost revocation was made. The owner's notes, or a host that has the record, are the only source.
- An object that names a known generation and does not open is not reported here. `kleya space recover <name>` without options finds it if it is a record.
- A host that cannot reach the store goes on with what it has until its grant expires, as after `revoke`.

---

## Assumptions and open questions

**Assumptions**

- `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.
- One read of the access record a minute for each attached host is an acceptable cost. It is about 43,000 requests a month.
- The rules for the order of access records were checked by an exhaustive search, within small bounds, of the events on two machines with the root key and three members, including the loss of every copy and the return of one. The search treats signatures and encryption as perfect and leaves out damaged copies on a machine's own disk.

**Decisions**

- *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
- *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, `recover`, `members`, `revoke`, `rotate-keys`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.
- *An unknown prefix is not an empty one.* **`init` fails if it cannot list.** S3 answers a read of a missing object with `403` to callers that may not list, so nothing else can tell a prefix in use from an empty one.
- *The same command finishes an `init`.* **There is no `--resume`.** The files on the host and the prefix say what is missing, and the user who sees a failure repeats the command anyway.
- *Any part of a Space blocks `init`.* **Not only `manifest.sealed`.** A Space whose manifest was never stored or was lost can still hold work.
- *Default by command, not by detection.* **`mount` is `optimistic`; Nodes are `strict`.** Who runs the command says whether a machine may be offline more reliably than a guess from its hardware or network. The cost is that a laptop which works offline while another host takes over its workspace diverges for longer. Its edits then go to quarantine and are not lost.
- *No comparison before each request.* **Only after a failure.** Most requests work between neighbouring builds, and a mounted Space must stay usable after `kleya update`.
- *A request of its own for `exec`.* **`ws-lease` answers from what the heartbeats know.** `status` counts unflushed files, and waits while the state of the daemon is locked, for example for a request to a slow bucket.
- *No guess of a branch.* **`--from` is needed.** An attach without it stays as fast as it is, and some workspaces are only for files.
- *A repository of its own is a warning.* **It is not refused.** It can be intended, for example for a second project.
- *No line in `kleya space exec`.* **Only what attaches says it.** `exec` also runs the commands that make the worktree.
- *Consent to a loss is a flag of its own.* **`unmount --discard` deletes a store, and `--force` and `--offline` do not.** Those two are used in a hurry, for a busy mountpoint or a lost connection, and neither is a decision about the edits.
- *Complete snapshots first.* **`recover --ws` restores an older complete snapshot by default and offers the newer one without its lost files only with `--accept-loss`.** The first loses recent changes and the second loses named files. Both losses are printed before the question, and the operator chooses.
- *The mark in the question.* **It is newer than every known mark and lease, instead of carrying the epoch and time of the snapshot's header.** A lease or another mark can be newer than that header, and the option would then be ignored without a word.
- *A mark protects against an older lease and nothing else.* **It is not used when the lease passes it.** A mark can be many flushes old. If only the content is damaged, the newest complete snapshot is the best repair. If the mark is needed, because the lease is gone or replaced, it is still the only choice that a verified lease vouches for, so it stays first and the question names anything newer.
- *Make the plan again after the question.* **Compare the whole plan under the lock, not only the lease.** The operator agreed to one snapshot and one list of lost files. A lock held during the question would block `gc` for as long as nobody answers.
- *Repair both roots in one run.* **`--shared` plans `union-cas` and `coord` together.** Refs are useless without their objects. Two commands would leave it to the operator to choose snapshots that fit.
- *Repair one workspace at a time.* **The plain check finds damage in the whole Space, and `--ws` repairs one lease.** Each repair fences the host that holds the workspace, so it should be a decision for each.
- *One command for both.* **`kleya space revoke` always changes the keys.** An owner who revokes a member expects it to be shut out of new content too, and the rotation adds no request.
- *Go on when records are in conflict.* **`revoke` and `rotate-keys` end the conflict themselves.** An urgent revocation must not wait for another command. All other commands stop, because they would choose one of the records without the owner knowing.
- *An option of `recover` for a lost record.* **No other command recovers one by itself.** The recovery gives up what the lost record said about revoked members, and only the owner can judge that. A command that did it silently would let anyone who removes the record also remove its revocations.
- *Search with the keys in two steps.* **The worker reports key IDs, and `kleya` derives their keys.** The Master Key never leaves `kleya`, and the worker gets only the object keys that it is to test.
- *Opening is the only proof.* **A key ID in the header of an object counts for nothing.** Whoever can write to the bucket can put any ID there. Only a holder of the keys can store something that opens.
- *The owner decides about each host that may have lost access.* **Neither count nor refuse its records in silence.** Counting them could give effect to what a revoked member stored. Refusing them would refuse the work of remaining members too. Nothing stored can tell the two apart, except the keys of the only lost record.
- *Do not revoke grants one by one.* **Name the member.** The owner has no list of issued grants, a refreshed grant would escape a list of digests, and comparing issue times would trust the clocks of several machines.
- *Let any host repair the record.* **A host that holds a newer record stores it again.** The root signature makes the source unimportant, and hosts that come later then see the current state.
- *Deliver keys through the store.* **Do not require the operator to reach each host.** Agents are often offline or behind a `kleyad` that the operator's machine cannot reach at that moment.
- *Exit `1` for a change with steps left.* **Do not reuse `76` or `74`.** `76` belongs to `kleya node revoke`, and `74` would suggest that the member still has access.
- *Revoking with the Node.* **`kleya node revoke` offers to do the same for each Space in which the Node is a live member, and `kleya terminate` does not.** It asks because this interrupts the member's work and may ask for the root key, and `--spaces` agrees in advance. `kleya terminate` ends the machine that holds the grant, after its Spaces have unmounted there. If the machine may have been copied, revoke the Node first or run `kleya space revoke`, which accepts any endpoint ID later too.
- *A command for the move, without a path.* **`store move` goes to the place that the configuration names.** A path on the command line would be a second place to say the same, and the next mount would stop because the two differ.
- *Say it, do not ask.* **`mount` prints where a new store is made.** A question before every first mount would hold up scripts and everybody who never moves a store. What it would protect is an old store below `XDG_STATE_HOME`, which stays whole and can be [taken over](05-loopback-nfs-and-recovery.md#a-store-of-an-earlier-version) later.
- *Unmount by hand.* **`store move` refuses a mounted Space instead of unmounting it.** The mount needs the root key and the options of the user again, and a command that fails between the two would leave a Space unmounted that nobody wanted to unmount.
- *Repeat the start, do not delay the unmount.* **`Unmount` is answered when the Space is unmounted, and whoever starts the next daemon waits for the lock.** A daemon that answers only once it has given everything up would keep every caller of an unmount waiting for `kleyad` and for its own tasks, and the start would still have to cope with an earlier daemon, a termination signal and systemd.
- *Leave the daemon running.* **`store move` does not end the daemon that it has started.** Another `kleya space mount` may use it by then, and ending it would unmount that.
- *Mount a Space that has work but no manifest?* **Yes, with default settings and a message.** A refusal would lock an owner out of work over lost settings, and a Node, or a host without the root key, could not repair it.
- *Mount one of which nothing is in the bucket?* **No.** Nothing can be lost by a refusal, and a mistake in `bucket` or `prefix` is noticed before a second Space grows there. A machine with `<name>.access` is not refused: it puts its access record back into the bucket before it attaches, so the prefix is not empty. `init` could not finish such a Space, so a refusal would leave no way on.
- *No option to replace a Space.* **`init` has no `--force`.** Moving the files away has the same effect and keeps the key.
- *Configuration before key.* **The configuration decides which of two `init` goes on.** It has one name for every key store, while keychain items of two Spaces differ in their account. An interruption between the two also leaves no key about which somebody has to judge whether it is needed.
- *`init` never deletes a key.* **Once both files are stored, it keeps them, also when the upload fails.** A lost answer looks like a failure, and the manifest is then in the bucket. The same command finds that out.

**Open questions**

- *How soon hosts notice.* A read a minute is recommended. A shorter interval costs more requests and narrows only the time in which a mounted Space stays open or a peer is still admitted, since a host reads the access record before it judges a stored record.
- *Encrypting old content again.* Is a command wanted that uploads a Space again under new keys and deletes the old objects? It would protect content that the former member never downloaded, at the price of a full upload.
