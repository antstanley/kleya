# 09 — Host Files

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Kleya maintainers · **Scope:** spaces

**Read first:** [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).

Host files are packages and build files that tools keep on the disk of the host while the project itself is in the mount. They can be made again from the project, are never uploaded, and are not encrypted. Losing them costs an install or a build.

`kleya-spaced` creates and deletes their directories. No tool uses them yet: [a change spec](../../changes/2026-12-26-packages_outside_the_mount.md) describes how `kleya space exec` will give them to pnpm, uv and Cargo.

---

## Responsibilities

1. Give programs of a workspace a directory outside the mount.
2. Keep the files of one workspace apart from those of another.
3. Delete the files when the workspace leaves the host, and show until then what they take.

---

## Directory

```text
$XDG_CACHE_HOME/kleya/workspaces/<space_id>/<ws>/    # default below ~/.cache, mode 0700
├── pnpm/                 # one directory for each tool
├── uv/
└── cargo/
```

- `kleya-spaced` creates it for the first `exec-env` that asks for host files, in a workspace that this host has mounted, holds, and may change by its grant. `$XDG_CACHE_HOME` is that of the daemon, and counts only if it is an absolute path.
- The directory for caches itself may be a link or have links in its path. It must belong to this user or to root, and must not be writable by every user, unless it has the sticky bit.
- Each part of the path from `kleya/` on is created with mode `0700`, or must be a directory of this user, not a link, and gets that mode.
- A path inside a mounted Space or inside a [local copy](08-local-copy.md) is refused, because the files would be stored for everybody who reads that Space. So is a volume that ignores who owns a file, as macOS can be told to do for an external disk. A volume that other hosts can use too, such as a home directory on NFS, is refused as well: hosts do not see each other's locks there, and one would delete what programs of another are using. `$XDG_CACHE_HOME` can then name a directory on a local disk. A directory in which the local store or the state of this host lies is never used and never deleted, also if the store is moved there while the directory is in use. No store can be [placed](05-loopback-nfs-and-recovery.md#place-of-the-local-store) in the directory of any Space, because the daemon of that Space would delete it.
- `store_dir` moves the local store and not this directory, which `$XDG_CACHE_HOME` alone moves.
- If the directory cannot be used, the answer has the reason in place of a path. Creating it takes at most 5 s, so a volume that hangs keeps no program from starting. At most `HOST_FILES_TURNS_MAX` (4) requests wait for the disk at a time, so that they cannot use up the threads of the daemon.
- `kleya/workspaces/` is never deleted. A program that goes on after a [deletion](#lifetime-and-disk-space) can make its directories again with an ordinary mode, and other users still cannot enter them.
- **One directory for each workspace.** Tools reuse what an install script has built. With a common directory, what one workspace has built would run in the others without a further step.
- **One daemon.** The daemon that uses the directory of a Space holds a lock on it (`flock`). A second one of the same Space, with another state directory, creates and deletes nothing there. A daemon that ends gives the lock up before its last deletion, and then takes it only to change names.

---

## Trust and secrecy

**Not encrypted.** Everything in the directory is readable on the disk. In the mount, ignored files are encrypted, with a key that exists only in memory.

| Who | Mounted Space | Host files |
|---|---|---|
| Programs of the same user, while the Space is mounted | Read and write everything in it | The same |
| Other users | Nothing | Nothing (`0700`) |
| Root | Refused by the server, but can act as the user | Reads everything |
| Who gets the disk, a snapshot of it or a backup | Encrypted data | Everything that was not deleted, and perhaps traces of what was |

Who cannot accept the last row encrypts the disk of the host, or switches host files off for the Space.

**Between workspaces.** The directories keep one workspace from using by accident what another has installed. They do not stop a hostile program: it runs as the same user and can write to every workspace that this host holds, in the mount and outside. A workspace that must not be influenced belongs on a Node of its own.

**Between hosts.** Nothing from here is uploaded, nothing from another host is put here, and no host serves these files to another one. So a stolen grant gives nothing here. The names in the path are a `SpaceId` in hexadecimal digits and a checked `WorkspaceName`, neither of which can lead out of the directory.

**Switching it off for a Space.** `host_files.disabled` in its [`SpaceConfig`](01-domain-model.md#entities) names the tools that keep their files in the mount. A host gets it with its next grant. It is a setting and no protection from a Node, which has the keys of the Space and can write anything to its disk.

---

## Lifetime and disk space

| Event | What `kleya-spaced` deletes |
|---|---|
| `unmount` with every option, `daemon stop`, a termination signal | The directories of the Space, after the last [step](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) |
| One of these stops at an error in step 1, 3 or 4 | Nothing until it is repeated and gets to the end, except the directories of workspaces that step 4 has released before the error |
| The grant ends or is revoked | The directories of the Space, after the unmount that follows, also if that fails even by force |
| A new grant before the old one ends | Nothing. If it leaves a workspace out, the directory stays until the workspace leaves the lease list |
| `ws release`, a takeover by another host, an attach that replaces the content of the workspace | The directory of this workspace |
| Start of the daemon, after a crash or a restart of the host | What is left of the Space, before any program gets a directory |

- **How.** A directory is first renamed to `.deleted-<ws>-<random>` beside it, which no workspace can be called, so that a new one can be used at once. Then it is removed from the inside. The daemon opens each directory relative to the one above and follows no link: a link is removed as such, also one that has taken the place of the directory. It does not enter a directory on which another file system is mounted. It gives itself access to directories in it that lack it.
- **Order.** The daemon notes at once what is to be deleted, and renames all of it before it creates a directory. So no program gets a directory that is about to go.
- **Programs that still run** find their files missing and fail. They are not stopped. One that writes to its old path makes it anew. A daemon that ends therefore looks once more as its last act, and one that goes on after a grant looks again at the next attach. What a program writes after that stays until the next start.
- **How long.** Deleting many files can take longer than somebody wants to wait. The answer to `Unmount` waits for at most 5 s, and no longer than 20 s after the request, because `kleyad` gives a request 30 s in all. The daemon then goes on for up to 30 s while it ends, and no longer keeps the next one from starting. The next start deletes the rest.
- **An error,** for example at files that `sudo` or a container has made as root, changes no exit code. It is logged, the answer to `Unmount` and `status` name the path that is left, `kleya` prints it on stderr, and the next deletion tries again.
- **Which Space.** At its start the daemon knows the `SpaceId` from its local store or its lease marks. Without either, for example after somebody has deleted the state directory, it deletes what is left at the next attach.
- **If no daemon of the Space starts again,** for example after a crash of a laptop, the files stay, readable for whoever gets the disk. `scratch clean --host-files` starts a daemon if there is none, and so deletes them. A daemon that is started with another `$XDG_CACHE_HOME` does not find them.

There is no limit, because no tool can work with a part of its files. `kleya space status` shows the size for each workspace and tool, and counts a file with several names once. `kleya space scratch clean <space> --host-files` deletes the directories without an unmount.

---

## Assumptions and open questions

**Decisions**

- *One directory for each workspace.* **Separate stores, at the price of a second download.** pnpm shares what install scripts have built between all projects of a store.
- *Delete at every end.* **An unmount that keeps the edits does not keep these files.** They are not encrypted, and an install or a build makes them again.
- *No limit.* **Show the size.** Deleting parts would break a project while it is used.
- *A lock on the directory, not on the Space.* **The lock of the daemon is in its state directory, and two daemons can have different ones.** Without another lock, the second would delete at its start what programs of the first are using.
- *No general mechanism in the mount.* **The server creates directories where it is asked to.** A program that has made a directory cannot be given a link, and the tools without a setting of their own do not accept one that is there already.

**Open questions**

- (None at this stage.)
