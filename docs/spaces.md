# Spaces Guide

A **Space** holds a Git or `jj` repository in your own S3-compatible storage. You open it as an ordinary folder on each of your machines, and on the [Nodes](nodes.md) where your agents work.

- **Work in one place, go on in another.** What you write is stored in your bucket within about half a minute, and commits and branches reach your other machines without a push.
- **Agents do not get in each other's way.** Each person or agent works in a **workspace**: a checkout of its own, which only one machine can change at a time.
- **Nobody else can read it.** Everything is encrypted before it leaves your machine. Your storage provider sees only encrypted objects.
- **It works like a local folder.** Files are fetched when a program reads them, and you can go on working for a while without a network.

A Space needs a bucket and the program `kleya-spaced`, which opens the Space on each machine. In short:

```bash
kleya cap enable spaces                                           # installs kleya-spaced
kleya space init work --bucket my-bucket --region eu-west-1       # once, on your own machine
kleya space mount work --ws main                                  # opens it at ~/space/work
cd ~/space/work/ws/main                                           # work here
kleya space unmount work                                          # stores everything and closes it
```

[Getting Started](getting-started.md#5-create-and-mount-your-first-space) goes through these steps one by one. **Keep a copy of the [root key](#initialize-kleya-space-init)** that `init` makes. Without it, nobody can open the Space as its owner.

## Typical topologies

### 1. Laptop + ephemeral cloud Nodes sharing one repository

Edit on your laptop in `ws/main`, and let a Node in AWS build, test or run an agent in `ws/agent-1`. Build folders such as `target/` stay on the disk of each machine. The machines exchange changes directly where they can, and otherwise through the bucket.

![Laptop and Node with one Space: the laptop has ws/main open as a folder, the Node has ws/agent-1. kleya-spaced on each serves the folder and keeps an encrypted cache and the build folders on the local disk. The two exchange changes directly over an encrypted connection, and store encrypted data in S3, R2 or Tigris.](assets/spaces-topology-hybrid.svg)

### 2. Multi-agent parallel swarm on one Space

Several agents work on the same repository at once, each on its own Node and in its own workspace. One of them, or you, [merges their work](#merging-the-work-of-several-agents). Results go to `artifacts/`, and agents divide tasks among themselves with [claims](#claiming-tasks-in-sharedclaims).

![Several agents on one Space: one repository with three workspaces, each held by one machine: ws/agent-1 on Node A, ws/agent-2 on Node B and ws/main on a laptop. All of them share results in artifacts/ and files in shared/.](assets/spaces-topology-swarm.svg)

### 3. Multi-workstation personal sync across any S3-compatible store

Open the same Space on your laptop, your desktop and a server at home, with a bucket at AWS, Cloudflare, or a MinIO of your own. To give another machine access, [attach the Space to it](#attaching-spaces-to-remote-nodes). Its files are encrypted, and so are the names of workspaces and machines.

### 4. Offline-tolerant travel and intermittent links

You can go on without a network. Files that you have opened before can be read, and your own workspace can be changed. The changes are stored when the network is back. If another machine has taken your workspace meanwhile, your edits are [kept apart](#epoch-fencing-exitcode75--wsquarantine) for you. See [Lease heartbeats and offline modes](#lease-heartbeats-and-offline-modes).

## Available plugins, storage backends, and adapters

You choose these when you create a Space. The rest works the same with every choice:

| Choice | Option of `kleya space init` | What you can take |
|---|---|---|
| Storage | `--bucket`, `--prefix`, `--region`, `--endpoint-url` | AWS S3, Cloudflare R2, MinIO, or [another S3-compatible store](#prerequisites--s3-compatible-storage-setup) |
| Where the root key is | `--key-store` | `file` (the default), or `macos-keychain`. 1Password works [with a step by hand](#initialize-kleya-space-init) |
| Version control | `--vcs` | `both` Git and `jj` (the default), `git` or `jj` |

Credentials for programs in a Space come from [stored secrets, logins on your machine or plugins](credentials.md). How the connections and the encryption work is in [Networking & Encryption](networking.md).

## Prerequisites & S3-compatible storage setup

Spaces work with any S3-compatible object store supporting conditional writes (`If-Match`, `If-None-Match: "*"`) and HTTP byte-`Range` reads:
- **AWS S3** (standard `AWS_*` credentials or profile)
- **Cloudflare R2** (`--endpoint-url https://<account-id>.r2.cloudflarestorage.com --region auto`)
- **Tigris** (`--endpoint-url https://fly.storage.tigris.dev --region auto`)
- **MinIO** (`--endpoint-url http://127.0.0.1:9000 --region us-east-1`). A member with write access may be able to set an object's modification time there, so remove bucket access as soon as a member leaves. A proxy in front of MinIO should drop `X-Minio-Source-*` request headers from members.

Conditional reads and writes were tested on AWS S3, Cloudflare R2 and MinIO. Tigris, Ceph and other stores were not tested.

Records in the bucket are judged by the time at which the store received them, so the store must:
- set `Last-Modified` itself when an object is written, and never let members choose it or write replicas;
- send `Date` with every response.

S3 directory buckets (names ending in `--x-s3` or `--xa-s3`) cannot be used, because renaming an object there keeps its old modification time. `kleya space init` refuses them with exit `2`. On Tigris, use a single-region or multi-region bucket: where reads can be briefly out of date, an operation may fail and succeed when repeated.

On AWS, `kleya node provider setup aws --space <name>` [makes a bucket](aws-setup.md#storage-for-spaces) with the right settings and gives your EC2 Nodes access to it. With `--space-access <bucket>/<prefix>` it gives them access to a bucket that you have. Without it, or for other hosts:

Each Node needs to read, write and delete objects under the prefix and to list the bucket. On AWS that is `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject` on `arn:aws:s3:::<bucket>/<prefix>/*`, and `s3:ListBucket` on the bucket, limited to the prefix. Do not allow deleting object versions, writing replicas, or changing bucket settings.

Each machine that opens the Space needs `kleya-spaced`:

```bash
kleya cap enable spaces             # on this machine
kleya cap enable spaces --node dev  # send it from this machine to a Node with the same operating system
```

A Node that you launch with `--space` has it already. From a Mac you cannot send it to a Linux Node: launch the Node with `--space`, or run `kleya cap enable spaces` on the Node.

**On Linux**, install `nfs-utils` (`nfs-common` on Debian and Ubuntu), and let your user run `sudo` without a password: `kleya-spaced` uses `sudo -n` for the mount. Nodes in AWS have both. A Mac needs neither.

## Initialize and mount a Space

### Initialize (`kleya space init`)

```bash
kleya space init work \
  --bucket my-kleya-spaces \
  --prefix team/work \
  --region eu-west-1 \
  --vcs both \
  --cache-max-gib 20 \
  --author-name "Alice Example" \
  --author-email "alice@example.com"
```

**First** it looks whether the prefix is free, before it writes anything. It refuses a prefix that holds a Space or parts of one (exit `2`), and one that it may not list (exit `74`). Other files, such as a `README`, and Spaces under prefixes of their own do not matter. See [the prefix is in use](troubleshooting.md#the-prefix-of-a-new-space-is-in-use-or-unknown-exit-2-or-74).

**Then** it makes the root key, with which only you can give access to the Space, and stores it on this machine. The settings of the Space go to `~/.config/kleya/spaces/work.json`. `--key-store` says where the key goes:

- `file` *(default)*: `~/.config/kleya/spaces/<name>.key`, which only your user can read
- `macos-keychain` *(macOS only)*: the Keychain, under the service `dev.kleya.space.<name>`
- 1Password needs a step by hand. Run `init` with `--key-store file`, and import the content of the key file into 1Password. Then set `"key_store": "op"` and `"key_selector": "op://..."` in `<name>.json`. `--key-store op` itself exits `2`
- `windows-credential-manager` does not work yet, and exits `2`

**Last** it stores the description of the Space, signed and encrypted, in the bucket. Only then it says `initialized space` and exits `0`. If that fails, run the same command again: it finishes the Space with the same root key.

It also prints the [author](#author-of-commits) that commits will have. Without `--author-name` and `--author-email`, it takes `user.name` and `user.email` from your global Git settings and the files that they include.

**Keep a copy of the root key.** Nobody can open a Space as its owner without it. `init` never replaces one: if this machine has a configuration, a root key or an access record of that name, it exits `2` and changes nothing here or in the bucket. The one exception is a Space whose `init` did not finish: the same command finishes it with the key that is there. To use the Space, run `kleya space mount <name>`. To change its settings, edit `<name>.json`. For a new Space, choose another name. A Space of which nothing is in the bucket or on the host cannot be mounted: see [there is nothing of the Space](troubleshooting.md#there-is-nothing-of-the-space-or-the-space-has-no-manifest). See also [`this host already has a Space`](troubleshooting.md#this-host-already-has-a-space-exit-2).

### Mount (`kleya space mount`)

```bash
# Mount at ~/space/work and immediately lease workspace "main"
kleya space mount work --ws main

# Custom mountpoint, and read-only after 120 seconds offline
kleya space mount work --mountpoint ~/work-space --ws main --lease-mode strict
```

`kleya space mount` starts `kleya-spaced` for this Space, gives it access [for 24 hours](#when-the-grant-expires), and opens the Space as a folder. The access has keys of its own: `kleya-spaced` never gets your root key. The folder is a network file system (NFS) that only this machine can reach. These are the exact commands:
- **macOS:** `/sbin/mount_nfs -o vers=3,proto=ticotsord,port=<S>,mountport=<S>,locallocks,nobrowse,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,nonegnamecache,nordirplus :/<space>/<token> <mountpoint>`, where `<S>` is a Unix socket that only you can open
- **Linux:** `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,lookupcache=positive 127.0.0.1:/<space>/<token> <mountpoint>` (uses `sudo -n` when non-root)

`<token>` is a random value that works for this one mount.

The first mount on a host creates the [local store](#what-stays-on-a-host) of the Space, and says where. To have it on another disk, [name the disk](#put-the-local-store-on-another-disk) before you mount:

```text
made a new local store for space 'work' at '/Users/me/.config/kleya/spaces/work' (volume '/', apfs, 212 GiB free)
```

If the directory for the mount has files in it, nothing is mounted and the command exits `2`. A Space that is mounted already stays where it is. To move it, unmount it first.

**Only you can use the mount.** Its files can be read and changed only by the user who runs `kleya-spaced`. Other local users and root get `Permission denied`, whatever the mode of a file says, so `sudo` commands inside the mount fail as well. Every file belongs to you, and setuid and setgid bits are dropped. A file can be at most 16 GiB.

Check mount, peer, and lease state:

```bash
kleya space status work
kleya space status work --json
```

### Where file contents come from

A mount shows every file at once, and fetches contents when a program reads them. The chunks that one read touches are fetched side by side, up to 16 at a time and 64 for all programs together, and the first read in a directory also brings some of its other small files in the background. More follow for as long as files of that directory are read. Small files that are stored close together arrive with one request.

- **Other hosts.** `kleya-spaced` connects by itself to every host that has the Space attached, right after an attach and then once a minute, up to 64 hosts. You do not have to configure anything. To be found, each host stores its relay and its network addresses in the bucket, encrypted so that only members of the Space can read them. A host that has just been attached can take a minute to appear in `kleya space status`. If a connection breaks, it is dialed again at once.
- **S3.** A chunk that no connected host has is read from the bucket. After each mount, `kleya-spaced` first has to learn which object holds which chunk. This runs in the background and takes longer the more the Space holds: for 50 GiB, about 5 seconds on a Node in the region of the bucket, and about 15 seconds at a round trip of 50 ms. Until then, reading a file that no connected host has can pause.

A program that reads a large file from start to end gets the next chunks before it asks for them.

You do not have to choose between them. `kleya-spaced` measures how fast each host and the bucket answer and how often they have what is asked for, and asks the best one first. If it takes unusually long, a second one is asked as well and the first answer counts. This happens for at most one in ten chunks. Occasionally a source that is not in use gets a request in the background, so that one that has become fast is noticed. Until enough has been measured, connected hosts are asked before S3.

A source that sends nothing for 5 seconds is given up. If that was a host, S3 is next, provided the bucket is known to have the chunk. A slow link is not a reason to give up as long as data arrives: fewer chunks are then fetched at once. On links of less than about 1 Mbit/s, reads can still take longer than 15 seconds and fail with an I/O error. Repeat them: the chunks that have arrived are cached.

### Choosing sources yourself

Give hosts a **site**, a label for where they are, and write rules for reading between sites. This is useful if traffic between two places costs money, or if a host should not serve others:

```bash
kleya space mount work --site home
kleya space attach work --node dev --ws agent-1 --site aws-eu-west-1
kleya launch --name worker --space work --ws agent-2 --site aws-eu-west-1
```

Rules are in [`hydration`](configuration.md#hydration-rules) of `~/.config/kleya/spaces/work.json`, on the machine from which you mount and attach. They go to each host with its attach, so mount or attach again after changing them. The site is signed into the host's grant: no host can choose its own, and other hosts see it only from there. Attach without `--site` and the host has none. A site never decides who has access.

`kleya space status work` shows each source with its strategy, hits, misses, failures and latency:

```text
source=s3 site=- strategy=adaptive inflight=0 hits=412 misses=0 failures=0 hedge_wins=3 p50_ms=31 p95_ms=74
site=home policy_blocked_reads=0 cache_used_bytes=27262976 cache_limit_bytes=21474836480 cache_evicted_chunks=0 cache_uncached_chunks=0
```

`policy_blocked_reads` counts reads that failed while a rule with `never` excluded a connected source.

## What is in a Space

A Space has these folders. They differ in who can change them and in where the files go:

| Path | What it is for | Who can change it, and where it goes |
|---|---|---|
| `ws/<ws>/` | **Your work.** One checkout for each workspace | Only the machine that holds the workspace. Edits are [stored in the bucket](#when-edits-are-stored) in the background |
| `repo/` | The repository itself: `repo/.git/`, and `repo/.jj/` if you use `jj` | You use it through Git and `jj`. Hosts with access to the whole Space [share branches and tags](#branches-that-all-hosts-share). The work of the others appears [below the name of their workspace](#commits-of-other-hosts). `repo/.git/kleya-space/allowed_signers`, the list of keys that sign commits, is read-only |
| `artifacts/` | [Results](#artifacts-and-shared) such as test reports and builds | Whoever publishes them. A published file is read-only |
| `shared/` | [Files that all hosts share](#files-in-shared), and [claims](#claiming-tasks-in-sharedclaims) on tasks in `shared/claims/` | Hosts with access to the whole Space. The bucket decides who creates, renames or removes a file, so these fail while you are offline. A host that is limited to workspaces can only make claims |
| [Ignored files](#spaceignore-and-local-scratch) in `ws/<ws>/` | Build folders such as `target/`, and local secrets | Only this host. Never uploaded, and not sent to other hosts |

All other paths at the top are read-only.

You cannot create files in `repo/` itself. Always work in `ws/<ws>/`.

### Extended attributes on macOS

macOS keeps extended attributes, such as Finder tags, in files named `._<name>`, as on every volume that has no attributes of its own. **They stay on the Mac that made them:**

- They do not move with a workspace. Other hosts do not get them in `shared/` or `artifacts/`, and `kleya space status` does not count them.
- Unmounting the Space deletes them with the local store. If the Mac loses power, the last attributes can be lost, and with them an empty file with such a name, but no other file.
- You can also set attributes on `ws/<ws>/` itself and on the other directories at the top. The files for them, such as `ws/._<ws>`, are the only ones that can be created there. An empty file with such a name can be created there as well, but no other host gets it.

**Do not give your own files such names.** A file of your own named `._<name>` is shared like any other, also an empty one, with two exceptions:

- If it has the format of these files (AppleDouble), as in some archives from a Mac, it is never stored in the bucket, and `kleya space status` does not say so.
- Several hosts can each create the same `._<name>` in `shared/` exclusively, so it does not work as a lock.

**Git and `jj` do not add these files**, because `repo/.git/info/exclude` of a new Space repository names them. If you replace that file with your own, add the line `._*`. What you add there counts for Git and `jj` in every workspace on this host. `git add -f` adds the files all the same. If a commit of an earlier version has some, [take them out](troubleshooting.md#files-_name-are-in-a-commit). In `repo/`, and in each `.git` and `.jj` in a workspace, `ls` does not show them, and you can remove a directory that has nothing else. In a bare repository of your own in a workspace, `git fsck` complains about them.

**If a command fails because of them:**

- `cp -R` can copy everything, report `unable to copy extended attributes` and exit with status 1, if an older version mounted the Space. Unmount the Space and mount it again, or use `cp -X`, which leaves attributes out.
- `rm -r` and `cargo clean` can end with `No such file or directory` for a `._<name>`, because macOS removes it together with `<name>` before they get to it. Use `rm -rf`, or run `cargo clean` again.

### `.spaceignore` and local scratch

Files in a workspace that match one of these patterns stay on this host and are never uploaded:

```gitignore
**/target/
**/node_modules/
**/.venv/
**/__pycache__/
**/.pytest_cache/
**/*.local
**/.env.local
```

You cannot change this list in this release: a file `.spaceignore` that you write has no effect. `.gitignore` has none on it either, so other build folders are uploaded. To keep a folder out of the bucket, have your tool write it into one of the folders above, such as `target/`, or outside the Space.

Packages of pnpm and uv, and most of what Cargo writes, are [outside the mount](#packages-and-build-files-outside-the-mount) for programs in `kleya space exec`.

## Workspaces (`jj` workspaces & `git` worktrees)

A workspace is a checkout of its own in `ws/<ws>/`: a worktree of Git, or a workspace of `jj`. Give one to each person and each agent. One host holds it at a time, and only that host can change its files. This is called its **lease**.

```bash
# Attach a workspace locally. A new one is an empty directory
kleya space ws attach work agent-1

# Attach it, and check out a branch or commit in it
kleya space ws attach work agent-1 --from main

# With another lease mode
kleya space ws attach work agent-1 --lease-mode strict

# List workspaces leased on this host
kleya space ws list work
kleya space ws list work --json

# Wait until every edit made so far is in the bucket
kleya space ws flush work agent-1

# Store the edits and release a workspace lease. The workspace is read-only from then on
kleya space ws release work agent-1

# Take over a workspace from another host, for example one that is gone
kleya space ws attach work agent-1 --takeover
```

An attach without `--from` says on stderr if the workspace is empty, and shows the command that fills it. See [Begin with `jj`](#begin-with-jj).

In every Space, Git checks files out with 16 processes from 100 files on, because each new file waits for the disk. `kleya-spaced` keeps `checkout.workers` in `repo/.git/config` at 16. To use another number for one command, run `git -c checkout.workers=4 worktree add ...`.

### Branches that all hosts share

**A host with access to the whole Space shares its branches, tags, `jj` operations, artifacts and the files in `shared/`.** That is your own machine, and a Node that you attached with [`--shared-write`](#what-a-node-may-change). If you commit to `main` on your laptop, `main` moves on every other host, without a push or fetch. A host that is limited to workspaces with `--ws` sees all of this, but [changes none of it](#commits-of-other-hosts).

- **If two hosts change a branch at once**, and neither commit contains the other, the one that is stored first keeps the name. The other is at `space-diverged/<branch>-<host>` on every host. Merge it into the branch, and it disappears. With `git` and `jj` together, [use one of these two ways](#merging-a-branch-that-has-diverged).
- **A branch that you have checked out never moves under your files.** If another host has moved it, the new value is at `space-shared/<branch>`. Merge or rebase onto it when you want it.
- **If two hosts change the same file** in `shared/`, or publish different artifacts under one name, the second one is kept as `<name>.conflict-<host>`.
- **It usually takes less than a minute** to reach other hosts. Those that are connected hear of a change as soon as it is stored, and the others look every 30 seconds. No workspace is needed.
- Stashes, hooks, and settings such as remotes stay on their host, and so does an artifact that was written directly to its path. Write it under another name and rename it, or use `kleya space artifact publish`.

`kleya space status` shows when shared data was last stored and received, and lists the copies.

#### Merging a branch that has diverged

With `git`:

```bash
git merge space-diverged/main-3f9c1a2b
jj git import                          # only if you use jj too
```

With `jj`, import first. Without that, `jj git export` refuses the branch with `Ref was in a conflicted state from the last import`:

```bash
jj git import
jj new main space-diverged/main-3f9c1a2b -m "merge"
jj bookmark set main
jj git export
```

### Commits of other hosts

This is how the work of a host appears that is limited to workspaces, such as a Node attached with `--ws`. What you commit in a workspace on one host appears in the repository of every other host that has the Space mounted, without a push or fetch. Look for it below the name of the workspace:

```bash
git for-each-ref refs/space
#   refs/space/agent-1/feature    the branch `feature` of the host that holds `agent-1`
#   refs/space/agent-1/head       the commit that `agent-1` is at, with or without a branch
git log space/agent-1/head
git merge space/agent-1/feature
```

Git takes `space/agent-1/feature` for short. `git branch -r` does not list these names, because they are no branches of a remote. `git log` shows them beside the commits with `--clear-decorations`.

`jj` does not see the work of other hosts by itself. Make a branch of what you need, and it is a bookmark:

```bash
git branch feature-1 space/agent-1/feature
jj git import                          # only in a workspace without a Git worktree
jj new main feature-1 -m "merge"
```

To go on with their work in a workspace of its own, begin there. `jj` has the commit after that:

```bash
kleya space ws attach work agent-2 --from space/agent-1/feature
```

A branch that you make does not follow the other host. For its newer commits, run `git branch -f feature-1 space/agent-1/feature`, and `jj git import` again where you need it.

Up to `v0.1.0-rc.9`, these commits were at `refs/remotes/space/`, and `jj` had them as `agent-1/feature@space`. Kleya copies them when you mount the Space with a newer version, and deletes the old ones after you have attached a workspace that uses `jj`. Update all your hosts. A host with access to the whole Space must not go back to an older version, because that would share `refs/space/` as if it were your own work.

- **It usually takes less than a minute.** The commit is stored with the next [flush of the workspace](#when-edits-are-stored), at the latest after about 30 seconds. Other hosts hear of it at once if they are connected, and otherwise look every 30 seconds. Large objects take as long as they need to download. If a Git command is changing branches on the other host at that moment, the commit appears there only after the next look, which can take more than a minute and a half in all.
- **Such a host needs a workspace to share its commits.** One that has the Space mounted without a workspace sees the commits of others. Its own go out with the next workspace that it attaches.
- **It moves no branch of yours.** You decide what of its work you merge.
- **Artifacts** of other hosts are in `artifacts/.ws/<ws>/`, which is read-only. A file reaches other hosts once it is renamed into place: write it under another name, such as `artifacts/.report.tmp`, and then `mv` it. One written directly to its path may be incomplete, so it stays on its host.
- **Tags and the state of your remotes**, such as `origin/main`, move with the workspace: the next host that attaches it has them. No other host sees them. If the next host has another tag of the same name, it keeps its own, and the other one is at `refs/space-diverged/tags/<tag>-<host>`. A tag that you delete on one host stays on others that already have it.
- **Some things stay on their host:** stashes, notes, hooks, Git settings such as remotes, and `shared/`, which is read-only there except for claims. A branch named `head` stays too, and so do artifacts that were not renamed into place. `kleya space status` names them after `local_only=`.

**When another host attaches the workspace**, it goes on where the last one stopped: with the files, the branch, what was staged, an unfinished rebase, and the history of `jj operation log`. If both hosts have changed a branch differently, yours stays and the other one is kept as `space-diverged/<branch>-<host>`. An artifact with other content becomes `<name>.conflict-<host>`. `kleya space status` lists both until you delete them. If the operations of `jj` on both hosts exclude each other, yours stay. Then make a new `jj` workspace from the branch that you need. Work that had no bookmark is at `space-diverged/<ws>-<host>`. The repositories of submodules stay on their host. On the new one, Git fails with `not a git repository` until you delete the file `.git` in the directory of each submodule and run `git submodule update --init`.

This needs Git 2.48 or newer, and `jj` 0.39.0 or newer if you use `jj`, installed where `kleya-spaced` runs. Older versions of Git refuse the repository of a Space with `unknown repository extension found: relativeworktrees`. A repository with SHA-256 objects or the `reftable` format, and a partial or shallow clone, stay on their host. `status` says why.

### Begin with `jj`

**A new workspace is an empty directory.** Before Git or `jj` can work in it, it has to become a worktree of the repository in `repo/`. Then `jj` can use it. You need `jj` 0.48.0 or newer, and a Space that was not made with `--vcs git`. Type the lines one by one.

**In a new Space**, begin the project and make the first commit:

```bash
kleya space ws attach work agent-1
cd ~/space/work/repo
git worktree add --orphan -b main ../ws/agent-1
cd ../ws/agent-1
jj git init --colocate
echo "# My project" > README.md
jj commit -m "docs: begin"
jj bookmark create main -r @-
jj log
```

**For every other workspace**, `--from` does all of this in one step. Give it the branch or commit to begin at:

```bash
kleya space ws attach work agent-2 --from main
cd ~/space/work/ws/agent-2
echo "Try the new parser" > notes.md
jj commit -m "docs: add notes"
jj bookmark create notes -r @-
jj log
```

**If you have a project already**, bring it into the new Space first:

```bash
cd ~/space/work/repo
git remote add origin https://github.com/example/project.git
git fetch origin
git branch main origin/main
kleya space ws attach work agent-1 --from main
cd ../ws/agent-1
jj log
```

If the main branch of your project has another name, such as `master`, use that in place of `main`.

- **On a Node**, put `kleya node exec dev -- ` before the `kleya` command. `kleya launch --space` and `kleya node harness --space` print it for you if the workspace is empty.
- **The bookmark makes your work a branch.** Hosts with access to the whole Space [share it](#branches-that-all-hosts-share), and the work of a limited one appears [below the name of its workspace](#commits-of-other-hosts). Move it with `jj bookmark set main -r @-` after more commits.
- **`jj` warns that it is `inside a Git worktree`** and proposes `jj workspace add`. Ignore that here.
- **Do not run `jj git init` in an empty workspace.** It would make a new repository, and no other host sees its commits. `kleya space status` [warns about that](troubleshooting.md#a-workspace-has-a-repository-of-its-own). In `repo/` it fails with [`The target repo already exists`](troubleshooting.md#the-target-repo-already-exists-or-not-a-git-repository).
- **With Git alone**, leave out the lines with `jj`, and commit with `git add .` and `git commit -m "docs: begin"`. In a Space made with `--vcs git`, `--from` makes a new branch with the name of the workspace. In any other, `--from` needs `jj`, and without it prints the Git command to use instead.
- **To have your commits signed**, work in [`kleya space exec`](#signing-with-jj).

### Using `jj` in a Space

`jj` normally hides the commits of a Git branch or tag that is gone, and removes their files from your workspace. In a Space a branch can go because another host has deleted it, so `kleya-spaced` switches that off in each `jj` repository of a workspace that you have attached. It sets `git.abandon-unreachable-commits = false` in [the settings of the repository](https://docs.jj-vcs.dev/latest/config/), which `jj` keeps in your configuration directory on each host. Your other settings stay as they are.

- **Commits of deleted branches stay visible** in `jj log`. Remove those that you no longer need with `jj abandon`.
- **If `jj` says that the working copy is stale**, another host has rewritten a commit that your work is built on. Run `jj workspace update-stale`. Your edits stay. Until the other host's operations arrive, both versions of the commit can show as divergent.
- **If you set the value to `true` yourself** in a repository, with `jj config set --repo`, Kleya leaves it, and `jj` can remove files again. A `true` in your own `config.toml` has no effect in a Space.
- **`jj util gc` cleans up on one host only.** Other hosts keep the commits, because their workspaces can need them. To free space on another host, run it there too. What it has cleaned up can come back when another host has used `jj` meanwhile, because the new operations may need it.
- **Setting up a new repository:** the setting is there after the next flush, usually within seconds, and always before anything of another host arrives. In a repository that you make in a subdirectory of a workspace with the Git repository of the Space, run `jj config set --repo git.abandon-unreachable-commits false` yourself.
- **If the setting cannot be made**, `kleya space status` says [`jj may hide commits`](troubleshooting.md#jj-may-hide-commits-or-files-disappeared-after-a-jj-command).

### Merging the work of several agents

**Let one agent on a Node of its own merge what the others commit.** The others need access to their own workspace only. The merging agent needs [access to the whole Space](#what-a-node-may-change), because it moves a [branch that all hosts share](#branches-that-all-hosts-share):

```bash
kleya space attach work --node agent-1 --ws agent-1              # one Node for each agent
kleya space attach work --node merger --ws merge --shared-write  # the one that merges
```

It fetches nothing. The commits of the others appear in its repository by themselves:

```bash
cd ~/space/work/ws/merge
git switch main                    # in a Space that you use with Git only
git for-each-ref refs/space
git merge space/agent-1/feature    # `main` then moves on every host
```

With `jj`, also if you use Git beside it, do not switch to `main`:

```bash
git branch feature-1 space/agent-1/feature   # a bookmark for `jj`
jj git import
jj new main feature-1 -m "merge"
jj bookmark set main
jj git export
```

After `git switch main`, the branch is checked out in this workspace. A branch that is checked out [does not follow the other hosts](#branches-that-all-hosts-share): their new value appears at `space-shared/main` instead.

- **Run nothing else on that Node.** Everything that uses the Space there has full access, not only the merging agent.
- **Do not build or test the work of other agents there.** Let a Node with access to one workspace do that, and let the merging agent act on the result.
- **Use one merging Node for each branch.** Two do no harm, but if they move the branch differently, both results are kept and someone has to [merge them](#merging-a-branch-that-has-diverged).
- **Renew its access before it ends**, after 24 hours unless you set another time: `kleya space attach work --node merger --ws merge --shared-write --grant-ttl-hours 720`. That is the longest time. Repeat all options, because without `--shared-write` the Node loses full access. `kleya node harness --space` does not renew access that is still valid.

An agent that only assigns or follows work does not need `--shared-write`. It can use [`shared/claims/`](#claiming-tasks-in-sharedclaims) without it, but cannot change other files in `shared/`.

### When edits are stored

`kleya-spaced` stores the edits of each workspace in the bucket by itself. It does so when nothing has changed for a moment, and at the latest after about 30 seconds if programs keep writing. Two flushes of a workspace begin at least 10 seconds apart. Every flush uploads the list of all files in the workspace again, so the pause grows with the number of files and with a slow connection, up to 5 minutes. Only new content is uploaded. A workspace that does not change uploads nothing.

- **A flush does not hold up your programs.** It stores the workspace as it was at one moment. What is written while it runs is stored by the next one.
- **If the connection breaks**, the edits stay on the host. The flush is repeated, at least once a minute, and goes on with what is already uploaded. `kleya space status` shows the workspace as `failing` until then.
- **If you need to know that everything is stored**, for example before you end a machine, run `kleya space ws flush work agent-1`. It also includes what the system has not written to the mount yet, and returns when all of it is in the bucket. If Kleya could not take something that a program wrote, for example because the disk was full, the command stores the rest, [names the files](troubleshooting.md#lack-something-that-programs-have-written-exit-74) and exits `74`. You can interrupt the command; the flush goes on.
- **Losing the host** loses what was not stored yet: usually the last half minute of edits, and the time that uploading them takes. An application that keeps several files consistent, such as a database, finds them as after a power failure.

A workspace can have about 250,000 files. Keep directories with many generated files in one of the [folders that are not uploaded](#spaceignore-and-local-scratch), such as `target/`.

Every snapshot stays in the bucket for at least 24 hours, so a workspace that changes all day needs more space there until you run [`kleya space gc`](#garbage-collection-unmounting-and-daemon-lifecycle).

## Artifacts and `/shared`

Put build results, logs or test reports into `artifacts/`. They are stored with the next flush of a workspace that the host holds, and the other hosts show them [in `artifacts/.ws/<ws>/`](#commits-of-other-hosts):

```bash
# Publish a local file (defaults to the file's basename if --key is omitted)
kleya space artifact publish work ./target/coverage.tar.zst --key ci/pr-42/coverage.tar.zst

# List published artifacts
kleya space artifact list work
kleya space artifact list work --json

# Fetch an artifact to local disk
kleya space artifact get work ci/pr-42/coverage.tar.zst ./coverage.tar.zst
```

`publish` copies the file completely before it appears under its key. If the copy fails, the disk is full or you press Ctrl-C, the key keeps its earlier version. The same happens if the file changes while it is copied. Publish to an existing key to replace it, also while a program reads the earlier version. A published file is read-only and cannot be renamed. On a host with access to the whole Space you can remove it, for all hosts.

You can also publish without `kleya`: write the file or a whole directory under another name, and rename it into place.

```bash
cd ~/space/work/artifacts
cp -R ~/build/dist .tmp-v1.4
mv .tmp-v1.4 v1.4
```

A file that you write directly to its final path is not published, because nobody can tell when it is complete. `list` leaves it out and says so on stderr.

### Files in `shared/`

Files under `<mountpoint>/shared/` are the same on every host. Hosts with access to the whole Space can change them, and others can read them. To hand something over to agents on other hosts, write it under another name and rename it:

```bash
echo "$RESULT" > shared/result.tmp
mv shared/result.tmp shared/result
```

- **Creating a file exclusively, `mkdir`, links, renames and removals are decided by the bucket**, so of several hosts exactly one succeeds. The only exception is a file whose name begins with [`._`](#extended-attributes-on-macos). The others get the error of a local disk, such as `File exists` or `No such file or directory`, or on macOS `Permission denied`. When the command returns, the change is stored, and what others find under a new name is complete. That takes a few tenths of a second.
- They fail with `Input/output error` if the bucket does not answer within 10 seconds or you are offline. The change can still have taken effect, so look before you repeat it.
- **Changes of the content** of a file are stored in the background, usually within half a minute, and also work offline. Connected hosts then get them at once, and others within another 30 seconds. With tens of thousands of files in `shared/`, each creation or removal takes a second or more, so keep large collections in `artifacts/` or a workspace. Appending to one file from several hosts makes `.conflict-` copies: give each agent a file of its own.

To let agents choose tasks, use claims, which end with the access of the host. A file in the rest of `shared/` stays until somebody removes it.

### Claiming tasks in `shared/claims/`

**To keep two agents from working on the same task, let each create a file for it in `shared/claims/` before it begins.** The bucket decides who is first, so of several hosts exactly one succeeds, and the others get `File exists`. These three ways work:

```bash
# In bash or zsh
cd ~/space/work
if (set -o noclobber; echo "agent-1" > shared/claims/issue-42) 2> /dev/null; then
  echo "issue-42 is mine"
fi

# When the task is done or given up
rm shared/claims/issue-42
```

```python
try:
    with open("shared/claims/issue-42", "x") as claim:
        claim.write("agent-1\n")
except FileExistsError:
    print("someone else has it")
```

In other languages, open the file with `O_CREAT | O_EXCL`. Do not look whether the file exists and then write it, and do not create it with `touch`: neither tells you whether you were first.

**Any other error means that you do not have the claim**, for example `Input/output error` if the bucket does not answer within 10 seconds or you are offline. If such an attempt did reach the bucket, the host releases the claim by itself once it has a connection again. Try again later.

- **A claim lasts until you remove the file or the host's grant ends**, whichever is first. Unmounting the Space does not release it. It also ends when the host is [revoked](#removing-a-member). If work takes longer than the grant, attach the Space again before the grant expires: the host then renews its claims. The claims of a Node that is gone become free by themselves when its grant ends.
- **Other hosts see within about 30 seconds that a claim was made or released.** A claim that you make is checked with the bucket at once, so two hosts never both succeed. A name that another host has just released can still give `File exists` for that time, so try again.
- A host that is limited to workspaces can change and remove the claims of its own workspaces only. One with access to the whole Space, such as your own machine, can remove any claim, for example that of an agent that has failed.
- Names have up to 128 letters, digits, `.`, `_` and `-`, and do not begin with `.` or `-`. The content has at most 4,096 bytes; a program learns that it is too long when it closes the file. A host can hold 64 claims at once for one workspace, and further ones fail with `Disk quota exceeded`. Subdirectories, links and renames are refused.
- If the host already has files of its own in `shared/claims/` from an earlier version, they are in `shared/claims.local/` from now on.
- Close a claim before you remove it. The system renames a file that is still open instead of removing it, which is refused with `Operation not permitted`.

**Claims coordinate agents that keep to them. They protect nothing.** Whoever has access to the bucket can delete or replace a claim. Give an action that cannot be undone, such as a deployment, a safeguard of its own.

## Attaching Spaces to remote Nodes

### Option 1: Attach to an already-paired Node

```bash
# Attach the Space and mount it at ~/space/work on the remote Node
kleya space attach work --node dev --ws agent-1 --grant-ttl-hours 24
```

Your own machine gives the Node access for a limited time: 24 hours, or `--grant-ttl-hours` from 1 to 720. The Node gets keys of its own and never your root key. Your machine therefore needs `kleya-spaced` (`kleya cap enable spaces`), the root key and access to the bucket.

`--ws` names the [workspaces that the Node may change](#what-a-node-may-change). Other options:
- `--mountpoint <PATH>`: where to mount the Space on the Node. Without it, the Space is mounted where it was before on that Node, or else at `~/space/<NAME>` of the Node's user
- `--no-mount`: attach without a mount, for a Node that may not mount, or that only passes file contents on to other hosts
- `--lease-mode strict|optimistic`: [offline lease policy](#lease-heartbeats-and-offline-modes) (default `strict` on Nodes; use `optimistic` if the Node has an unreliable connection)
- `--site <LABEL>`: where the Node is, for [rules about sources](#choosing-sources-yourself)

A Space that is mounted stays where it is: another `--mountpoint`, or `--no-mount`, is then refused with exit `2`. If the directory for the mount has files in it, nothing is mounted and the command exits `2`, because the mount would hide them.

### Option 2: Single-pass launch + attach

```bash
kleya launch --name worker --space work --ws agent-1 --lease-mode strict --connect
```

You can also attach on demand right before starting a coding harness:

```bash
kleya node harness dev --pty --space work --ws agent-1 -- claude
```

The harness, and the shell that `launch --connect` opens, run in `ws/agent-1` of the Space on the Node, with its [credentials](#space-credentials-kleya-space-creds) and [author](#author-of-commits). Both do what [`kleya space exec`](#programs-in-a-workspace) does there with `--no-watch`. A `RemoteJob` runs outside of the workspace.

A Node that was launched with an earlier release refuses this, because `kleya node update` does not replace the `kleya` of its programs. Let the Node [update that itself](getting-started.md#6-update-kleya).

The harness goes on under the grant that the Node has if that is live and allows what you ask for. stderr then says what it allows, which can be more than you asked for, and when it ends. Otherwise the Node gets a new one for 24 hours.

### What a Node may change

A Node can change only the workspaces that you name:

```bash
kleya space attach work --node dev --ws agent-1               # one workspace
kleya space attach work --node dev --ws agent-1 --ws agent-2  # two; the first one is attached
kleya space attach work --node dev --shared-write             # the whole Space
```

On a machine of your own, [start `kleya-spaced` there first](nodes.md#a-space-on-your-own-machine).

With `--shared-write`, the Node is not limited: everything that uses the Space there can change any workspace, and the [branches, tags, artifacts and `shared/`](#branches-that-all-hosts-share) of all hosts. A branch or file that is deleted there is deleted on every host. Give it only to a Node that needs it. Without it, the Node can read shared data but not change it, except for [claims](#claiming-tasks-in-sharedclaims). `kleya launch --space` and `kleya node harness --space` take one `--ws`, by default `main`, and `--shared-write`. `kleya space members work` shows what each host may change. Your own machine can always change everything: it has the root key.

**The limit protects changes, not secrets.** Other hosts do not accept a workspace or shared data from a Node that may not change it. The commits, branches and artifacts that the Node makes do reach them, [under the name of a workspace](#commits-of-other-hosts) that it may change. The Node can still read the whole Space, and with its access to the bucket it can delete or overwrite objects. Put work that must be kept apart from a Node into another Space.

**Renew a grant before it ends** by repeating `kleya space attach`, with a longer time if you like (`--grant-ttl-hours`, at most 720). Repeat every other option too, because each attach sets them anew: without `--shared-write` the Node loses full access, and without `--site` its label. The command says on stderr what the Node loses. The last grant is replaced, not revoked: whoever has tampered with the Node could go on using it until it ends. If you no longer trust a Node, [remove it](#removing-a-member) instead.

**A workspace that the new grant leaves out** becomes read-only on the Node. The Node stores its edits, commits and branches first. If the new grant does not take effect, the Node goes on with the last one. If it cannot, for example because the bucket does not answer, it keeps them, and the command says so. Until they are stored, `kleya space unmount` on the Node fails, and with `--force` it keeps the local store. Attach again with a `--ws` for that workspace too, and the Node goes on where it was. A Node that loses full access stores its shared data first in the same way. If it cannot, its commits and artifacts go out with a workspace that it may still change, and other changes in `shared/` wait until it has full access again. Before another host can use the workspace, it has to [take it over](#lease-heartbeats-and-offline-modes) with `kleya space ws attach work <ws> --takeover`: the Node cannot release what it may not change.

### A Node that cannot mount: a local copy

**This is a preview for tests, and parts of it are missing.** `kleya --help` therefore does not show the option.

Most containers, and some small virtual machines, do not allow a mount. `kleya-spaced` can keep the workspace there as ordinary files, and take over what programs change every few seconds:

```bash
kleya space attach work --node ci --ws agent-1 --copy
```

On the Linux machine itself, `kleya space mount work --ws agent-1 --copy` does the same. If a mount is impossible and you leave `--copy` out, the command fails and says why. It never makes a copy by itself.

**What works today:**

- Work with Git in `ws/<ws>/`, also in `kleya space exec` and `kleya node harness --space`. Edits and commits are stored in the bucket like those of a mount, and `kleya space ws flush` waits for them.
- Commits and branches of other hosts arrive. A branch that exists in the copy already is not moved: the other value is at `space-diverged/<branch>-<host>`.
- If the disk ignores case, it cannot hold both `Foo` and `foo`. One of two such branches or tags is then at `space-diverged/<branch>-<host>` or `refs/space-diverged/tags/<tag>-<host>`, and `kleya space status` names it. Work on that branch as on any other: the next host that attaches the workspace has it as `foo` again, with your commits. If you delete it, `foo` is deleted there. A remote-tracking ref such as `origin/foo` is left out here, and the next host has it. Two such files in one workspace cannot be copied, and the command names the file.
- After a crash or a restart, repeat the command to go on. If another host takes the workspace, your edits are kept.

**What does not work yet:**

- **`jj`.** The copy has no `.jj/`. Use Git there. A workspace that has only a `jj` checkout and no Git worktree is refused.
- `shared/`, claims and `artifacts/` are not there. `kleya space artifact list` lists artifacts, but `publish` and `get` need a mount, and so does `kleya space quarantine restore`.
- `--shared-write` is refused. A copy is always limited to its workspaces.
- `kleya launch --space` has no `--copy`. Launch the Node first, and then attach.

**What you should know:**

- **The files are not encrypted**, neither those of the workspace nor the whole history in `repo/`. Root, and whoever has the disk, can read them. They are deleted at the unmount, but not if the daemon is killed.
- **Everything is copied before you can begin**, up to 1,000,000 files, and not only what is read. The disk needs room for all of it, and must be ext4, XFS or the disk of a container. macOS refuses `--copy`.
- **A program is not stopped** when another host takes the workspace or the bucket cannot be reached, unless it runs in `kleya space exec` without `--no-watch`. Its folder is then moved to `ws/.quarantine/`.
- **At the unmount**, a file that could not be stored stays on the disk. The command names it and exits `74`.

## Removing a member

A Node or person has two things that must both end: the right to take part in the Space, and the access to the bucket.

1. If the host still cooperates, run `kleya space unmount work` there first, so that its edits are stored. Edits that it has not stored by the revocation are not accepted any more.
2. End its access to the Space, on a machine with the root key. The host need not be reachable:
   ```bash
   # A Node by its name, also one that you have already revoked with `kleya node revoke`
   kleya space revoke work --node dev

   # Any other host by the endpoint ID that `kleya space members` shows
   kleya space revoke work --member <ENDPOINT_ID>
   ```
   If you no longer trust a Node at all, [`kleya node revoke dev`](nodes.md#revoking-a-node) revokes the Node and then offers to do this for every Space in which it has access.
3. Remove its bucket credentials or role with your storage provider. Steps 2 and 3 can be done in either order. Do not wait for one before you do the other.
4. Replace the credentials that it received through `kleya space creds`, at whoever issued them. `kleya space revoke --node` names the [stored secrets](credentials.md#stored-secrets) among them, and `kleya creds status` lists them for every Node.
5. Run [`kleya space recover work`](#checking-and-repairing-stored-records) to see whether anything was damaged.
6. Run `kleya space members work` on every other machine that has the root key. Each then remembers the revocation. Otherwise it could be shown an older state of the bucket and, without noticing, give the former member access again or accept what the member stores. `kleya space gc` could then delete files that others still need. If you have only one such machine, write down whom you revoke: if its copy is damaged, there may be no other record of it.

`kleya space revoke` asks first. It releases the workspaces that the member held, gives all other hosts new keys, and tells the hosts that it can reach. The rest notice within about a minute. What the member had stored before stays readable and valid.

A grant also ends by itself, after 24 hours unless `--grant-ttl-hours` said otherwise. Its keys stay valid then, so run `kleya space rotate-keys work` if the former member might still read the bucket.

**What a former member can still do.** It keeps what it has copied. Until its bucket access is gone, it can also read everything that was stored before the revocation, and delete or overwrite objects, which can make a workspace unavailable or stop `kleya space gc`. What hosts store with the new keys it cannot read. An upload that a host began before it noticed the change, which takes up to about a minute, still has the old keys. Files that nobody has changed since keep them too. It can still recognise the names of hosts and workspaces that it knows in the bucket. Nothing that it stores after the revocation is accepted by a host or machine that knows of the revocation.

**Give access again** with `kleya space mount` or `kleya space attach`, as for a new host. The command says that the host was revoked before.

### Who has access

```bash
kleya space members work
kleya space members work --json
```

This lists each host whose grant is still good, with its Node name if you have paired it, its role and workspaces, when its grant expires, whether it has the current keys, and which build of `kleya-spaced` it runs. `outdated` stands behind a host that [has to be updated](#update-the-hosts-of-a-space). A host that has unmounted the Space is not listed, even if its grant has not expired. If a record cannot be read that may belong to such a host, the command names it and exits `1`.

### Changing the keys

`kleya space rotate-keys work` gives the Space new keys without removing anybody. Files stored before are not encrypted again, so whoever has the old keys and access to the bucket can still read those. If a master key has leaked, a rotation does not help: create a new Space and copy your files.

Both `revoke` and `rotate-keys` first make sure that every host with access can receive the new keys. If one cannot, they name it, change nothing and exit `2`. [Troubleshooting](troubleshooting.md#a-host-cannot-get-the-new-keys) says what to do for each reason. For an urgent revocation, add `--allow-undelivered`, and attach the hosts that were named again afterwards.

If a command is interrupted or exits `1` or `74`, run it again. That is always safe.

### A damaged local copy

Each machine with the root key keeps the newest access record that it has seen in `~/.config/kleya/spaces/<name>.access`. If that file is damaged, every command that uses the root key exits `2` and names it. Once the file is deleted, the machine believes what the bucket shows. So first let everyone who may have a newer record put it back:

1. On every other machine with the root key, run `kleya space members <name>`.
2. Leave the Space attached on every host that has it, with access to the bucket, and wait two minutes.
3. Delete the file and run `kleya space members <name>`. If it reports a conflict, run `kleya space rotate-keys <name>` and then `members` again. If it reports an object as `unknown-key`, a newer record existed and nobody has put it back. Go on with [A lost access record](#a-lost-access-record) then, instead of step 4.
4. Run `kleya space revoke <name> --member <ENDPOINT_ID>` for each host that is listed and should have no access. If there was no other machine in step 1 and no attached host in step 2, do this for every host that you ever revoked and did not attach again, whether it is listed or not.

These steps cannot show that a revocation is missing. If you are not sure that one of the other machines or hosts had seen the last one, go by your own notes. Revoking a host twice does no harm.

### A lost access record

The access record lists who was revoked and which keys the Space has used. The bucket has it, and so do every machine with the root key and every attached host. If all of them have lost it, files stored under its keys do not open, although your root key can still derive those keys. `kleya space recover --lost-record` finds the keys by looking at what is stored, and writes a new access record.

**It removes every host from the Space.** Whom you had revoked is lost with the record, so nobody keeps access. You attach again the hosts that should have it.

1. Let everyone who may still have the record put it back: leave the Space attached on each host for two minutes, and run `kleya space members <name>` on your other machines with the root key.
2. See what is lost. If one of your hosts or this machine still has a record that the bucket lacks, that is put back. Nothing else changes:
   ```bash
   kleya space recover work --lost-record --dry-run
   ```
3. Decide about each host on an `undecided` line. It has stored something, and nothing shows whether it still had access then. **If you had revoked it, what it stored afterwards would be accepted again**, so the command changes nothing until you have given one option for each of these hosts:
   ```bash
   # It had access whenever it stored something: all of it counts.
   kleya space recover work --lost-record --dry-run --keep <ENDPOINT_ID>
   # You had revoked it: what it stored after that time does not count.
   kleya space recover work --lost-record --dry-run --revoked <ENDPOINT_ID>@2026-12-20T09:15:00Z
   ```
   Go by your own notes, and not by whether you know the host. If you are not sure when you revoked it, give an earlier time. `--keep` does not give the host access. Also give `--revoked` for every other host that you remember having revoked: the command cannot ask about a revocation after which nothing was stored. The `lease` lines name the host that last wrote each workspace, the time and the snapshot; `writer=owner` was one of your own commands.
4. Run `kleya space unmount work` on every host, so that its edits are stored. Edits that are not stored by then are not accepted from it later.
5. Run the command without `--dry-run`, with the same `--keep` and `--revoked`. It asks first and needs a terminal. Everything that hosts have stored so far counts, except what those given with `--revoked` stored after their time.
6. Run each `kleya space recover work --ws <WS>` that it prints, and then [attach](#attaching-spaces-to-remote-nodes) the hosts that should have access. It lists those that seemed to have it, but a host that had unmounted is not among them.

`unopened` lines are objects with keys that your Space never had, or damaged ones. They are left alone. If someone else can write to your bucket, take that access away.

If there are more than 1,024 unknown keys, the command stops with exit `2` and changes nothing, because a real one may be hidden among them. Take away the access of whoever stored the objects first. Then delete the objects whose keys are on the `unopened` lines, which open with no key of your Space, and repeat the command until the message is gone.

If it finds nothing lost, that does not prove that no revocation is missing: a record leaves no trace if nothing was stored after it. Run `kleya space revoke work --member <ENDPOINT_ID>` for each host that you remember having revoked.

If the command is interrupted, run it again. If it then finds nothing lost, but a workspace is still held, it tells you to run `kleya space rotate-keys`.

## Unattended hybrid commit signing & `verify-commit`

Git and `jj` sign the commits that you make in `kleya space exec`, without a question and without a key of your own. Git signs each commit when you make it, and [`jj` when you push it](#signing-with-jj). Each workspace has its own key for this, which `kleya-spaced` keeps in memory. You can then [check](#author-of-commits) from which workspace a commit came. To switch it off, give `space init` the option `--no-commit-signing`.

How it works:

- **`kleya space exec work --ws agent-1 -- <cmd>`** runs `<cmd>` with the workspace's active session credentials, author identity (`GIT_AUTHOR_*`, `GIT_COMMITTER_*`, `JJ_USER`, `JJ_EMAIL`), `KLEYA_SPACE`, `KLEYA_SPACE_WS`, and `GIT_CONFIG_*` entries that turn on signing and point `gpg.ssh.program` at the `kleya` that runs `exec` and `gpg.ssh.allowedSignersFile` at `<mountpoint>/repo/.git/kleya-space/allowed_signers`. `JJ_CONFIG` does the same for `jj`. It [stops `<cmd>`](#programs-in-a-workspace-that-was-lost) if the workspace is lost.
- **`kleya space sign-commit -Y sign`** is what Git and `jj` call then, as `kleya -Y sign`. `kleya-spaced` signs the commit for the workspace in `KLEYA_SPACE` and `KLEYA_SPACE_WS` and adds an OpenSSH `SSHSIG` signature and a hybrid `mldsa65-ed25519` commit attestation. The key never leaves its memory.
- **`kleya space sign-commit -Y verify|check-novalidate|find-principals`** has `ssh-keygen` check a signature, so `git verify-commit` and `git log --show-signature` work in `kleya space exec` too.

### Signing with `jj`

`jj git push` signs your commits before it sends them. You need no setup:

```bash
jj commit -m "feat: add search"
jj bookmark create search -r @-
jj git push --bookmark search   # signs the commit, and then pushes it
```

- **Until the push, commits are unsigned.** For work that is merged inside the Space and never pushed by its author, sign it yourself: `jj sign -r <revisions>`.
- **Signing gives a commit a new ID.** The change ID stays, and `jj` rebases what is built on the commit. If you have noted a commit ID, look it up again after the push.
- **If signing fails, nothing is pushed.** `jj git push` exits `255` and shows the reason, for example that `kleya-spaced` does not run. All other commands of `jj` go on working.
- **These commits stay unsigned:** those of other authors, those that are on the remote already or that `jj` takes for immutable, and everything that you push outside `kleya space exec` or with `git push`.

**Your own settings of `jj` stay**, except those for signing and `git.abandon-unreachable-commits`. `kleya space exec` puts your files into `JJ_CONFIG` and adds a directory of its own at the end. Settings in `/etc/jj` count too. Four things to know:

- **If `jj config set --user` fails with `Permission denied`**, you have no settings file yet. Create it, and repeat the command: `mkdir -p ~/.config/jj && touch ~/.config/jj/config.toml`. If you use `XDG_CONFIG_HOME`, create it there.
- **Settings of one repository win.** If you have set another signing program or backend with `jj config set --repo`, `jj` signs with your own key, and `kleya space verify-commit` does not accept the commit.
- **Do not set `JJ_CONFIG` in a startup file of your shell.** It would replace the one of `kleya space exec` in every shell that you open there, and `jj` would not sign.
- **If `space exec` says `jj does not sign commits in this command`**, the reason follows, such as a mistake in your settings or a `jj` older than 0.39.0. The program starts all the same. If `jj` was not on the `PATH` when you started `space exec`, nothing is said, and `jj` does not sign.

### Author of commits

`kleya space exec` sets the author and committer for Git, and the user for `jj`. Name and email are looked up one by one:

1. The `git` preset, if you have synced it (`kleya space creds sync work --preset git`).
2. `author_template` in `~/.config/kleya/spaces/<name>.json`, which `space init` writes. `{workspace}` in it becomes the name of the workspace.
3. An invented one, `kleya-space-<ws> <<ws>@<space>.kleya.invalid>`. `space exec` then says so on stderr, for each program that it starts.

To give a Space that you made earlier an author, add `author_template` to that file and mount or attach the Space again. `space init` cannot do this, because it refuses a Space that exists.

```json
"author_template": { "author_name": "Alice Example", "author_email": "alice@example.com" }
```

`kleya space verify-commit` prints the author that the Space has for the workspace, also if the commit was made with that of the `git` preset.

Check who signed a commit. The Space need not be mounted:

```bash
kleya space verify-commit work HEAD
kleya space verify-commit work HEAD --json
```

Exits `0` if verified. If not, it exits `1` and prints `verified=false` with the reason, also for a commit that is not signed. Any other code means that the commit [could not be checked](cli-reference.md#kleya-space-verify-commit).

Commits can be signed while the store is unreachable. Their attestations wait on the host and must reach the store within five minutes of the signing certificate's expiry, which is at most that of the grant. They are uploaded before the next flush. If the daemon stops first, they stay in the [local store](#what-stays-on-a-host) until the Space is mounted again, which can be too late for them to count. A commit without a stored attestation is not verified; sign it again under the current lease.

## Space credentials (`kleya space creds`)

Give programs in a Space a login, such as one for GitHub or for a coding agent. Kleya asks you first, unless you have [approved a stored secret in advance](credentials.md#approving-secrets-in-advance), and keeps the values only in the memory of `kleya-spaced`:

```bash
# For programs on this machine
kleya space creds sync work --preset github --preset agent

# For programs on a Node
kleya space creds sync work --preset github --preset aws --node dev

# Secrets that you have stored with `kleya creds store`, one of them under another variable
kleya space creds sync work --preset agent --preset npm=NODE_AUTH_TOKEN --node dev

# Also store them encrypted in the bucket, where every member of the Space can read them
kleya space creds sync work --preset github --persist-s3

# Run a command with these credentials
kleya space exec work --ws agent-1 -- gh pr status

# Remove them from memory
kleya space creds revoke work
kleya space creds revoke work --node dev
```

`creds revoke` ends the session credentials and not the host's access to the Space. For that, see [Removing a member](#removing-a-member).

The [Credentials Guide](credentials.md) says which names (`--preset`) there are and where the values come from.

## Offline writes, epoch fencing (exit `75`), and quarantine recovery

### Lease heartbeats and offline modes

`kleya-spaced` checks in S3 every **20 seconds** that this host still holds its workspaces, also while you change nothing. If another host has taken one over, it becomes read-only here within that time, and your edits go to [quarantine](#epoch-fencing-exitcode75--wsquarantine). The lease mode says what happens while S3 cannot be reached:

- **`optimistic` mode:** You can go on writing for as long as you are offline. If another host takes the workspace over meanwhile, both of you change it until you are online again, and then your edits go to quarantine.
- **`strict` mode:** After **120 seconds** without a successful check the workspace is **paused**: it is read-only, and `kleya space status` shows it as `paused`. Your edits stay on this host, and nothing is moved. A program that has a file open, or opens an existing one, may see the error `Read-only file system` only when it saves or closes the file. As soon as S3 answers and nobody has taken the workspace, you can write again without attaching it anew.

| Command | Lease mode without `--lease-mode` |
|---|---|
| `kleya space mount` | `optimistic`, because your own machine may sleep or lose its network |
| `kleya space attach --node`, `kleya launch --space` | `strict`, because a Node without a network is usually about to be replaced |
| `kleya node harness --space` | The mode in which the Node holds the workspace, and `strict` if it does not |
| `kleya space ws attach` | The mode with which the Space was last mounted or attached on this host |

Attach a workspace again with `--lease-mode` to change its mode. It applies at once.

Time in which the host sleeps counts too. When a `strict` workspace has reached its limit, for example after your laptop has slept, writes wait for up to 5 seconds for one more check, so work goes on if the network is back by then.

- **Files that this host does not have**, while you are offline: a read waits for a source and fails with an I/O error after 15 seconds. Files that are cached or changed locally stay readable meanwhile. See [Where file contents come from](#where-file-contents-come-from).

### Programs in a workspace

`kleya space exec work --ws agent-1 -- <cmd>` starts `<cmd>` in `ws/agent-1` of the mount. If you are in a directory inside that workspace already, it starts there. Without `-- <cmd>` it opens your login shell. If the Space is not mounted, it starts nothing, exits `2` and says which command mounts it.

The variables of [synced credentials](#space-credentials-kleya-space-creds) replace those that you have set. If the Space has one of `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` and `OPENAI_API_KEY`, the others are removed, so that a coding agent never finds two logins.

`kleya node harness --space` and `kleya launch --space --connect` also take `--preset`, for a [secret of one program](credentials.md#secrets-for-one-program). It replaces what the Space has for that variable, in this program only.

### Packages and build files outside the mount

Installing packages creates tens of thousands of files, which takes minutes in a mount. For programs in `kleya space exec`, `pnpm` and `uv` therefore keep them on the disk of the host, in `~/.cache/kleya/workspaces/<space-id>/<workspace>/`. An install then takes seconds. `node_modules/` and `.venv` in the workspace have links to them. `cargo` keeps its intermediate files there, and the finished programs in `target/`. You need pnpm 11.23, uv 0.11.25 or Cargo 1.91, or a later version. With an older one, everything goes on as before.

```bash
kleya space exec work --ws main -- pnpm install
kleya space exec work --ws main -- uv sync
kleya space exec work --ws main -- cargo build
```

What you should know:

- **They are not encrypted,** unlike the files in the mount. That includes your compiled code, and what a build puts into it. Other users of the host cannot read them, but whoever gets the disk can.
- **`store_dir` does not move them.** They stay in `~/.cache/kleya/workspaces/`, also if the [local store](#put-the-local-store-on-another-disk) is on another disk. `XDG_CACHE_HOME` in the environment of `kleya space mount` moves them.
- **They are deleted** when the Space is unmounted or its access ends, and when another host takes the workspace. Install and build again after the next mount. If the links are left and lead nowhere, `kleya space exec` says so. Delete `node_modules/` before you repeat `pnpm install`, because some versions answer `Already up to date` and repair nothing.
- **Your own settings win.** If the project, your own configuration or a variable says where packages or build files go, `kleya space exec` leaves that tool alone. If it cannot tell, it does so too and says why. It also leaves Cargo alone if a build script, or a crate that it uses, seems to start another Cargo, because the two could wait for each other for ever.
- **A directory that you have already is replaced.** The next install deletes a `node_modules/` or `.venv` that is in the mount, with everything that you have put into it. `kleya space exec` names it before it starts the program, if it is in the directory where you start, in one above it, or beside a lock file or settings file that the project tracks. It deletes nothing itself.
- **Install global programs outside `kleya space exec`,** or with `--no-host-files`. What `pnpm add -g` installs inside is a link to these packages and stops working at the unmount.
- **Start pnpm, uv and Cargo through `kleya space exec`,** also from an editor. Elsewhere they do not know the place, and install or build in the mount again.
- **An old `target/` stays.** The first build compiles everything once more. Delete `target/` before it to free the space. `cargo clean` in `kleya space exec` deletes both parts.

To keep packages and build files in the mount:

| For | Do this |
|---|---|
| One command or shell | `kleya space exec work --ws main --no-host-files -- pnpm install` |
| A project | pnpm: `virtualStoreType: project` in `pnpm-workspace.yaml`. uv: `preview-features = []` under `[tool.uv]` in `pyproject.toml`. Cargo: `target-dir = "target"` under `[build]` in `.cargo/config.toml` |
| A Space | [`host_files`](configuration.md#per-space-configuration-configkleyaspacesnamejson) in its file |

`npm` and `pip` can only install into the project and stay slow. An environment of `python -m venv "$KLEYA_HOST_DIR/venv"` is outside the mount, and `kleya space exec` sets that variable.

`kleya space status` shows what they take for each workspace and tool. There is no limit. `kleya space scratch clean work --host-files` deletes them all without an unmount. Some bundlers and TypeScript projects do not work with links, and some scripts look for build files in `target/`, see Troubleshooting for [packages](troubleshooting.md#cannot-find-module-or-ts2307-in-a-space) and [Cargo](troubleshooting.md#cargo-hangs-or-build-files-are-missing-in-target).

### Programs in a workspace that was lost

`kleya space exec` checks its workspace every two seconds. If the workspace is paused, or another host has taken it, the program is asked to end (`SIGTERM`), is killed 10 seconds later, and the command exits `75`. If the workspace is lost already, the program is not started. Only the program itself is stopped, so one that starts others must end them.

With `--no-watch` the program goes on, and only its writes fail. It is still not started in a workspace that is lost already.

`kleya node harness --space` and `kleya launch --space --connect` use `--no-watch`, so that a short loss of the network does not end a session. A coding agent there gets `Read-only file system` for every write, and may report this as a problem of the files or the machine. Look at `kleya space status` for the Space on the Node before you follow its advice.

### Chunk cache and disk space

Each Space caches the file content it has fetched, encrypted, up to `cache_max_gib` (20 GiB by default). When the cache is full, the content that was not used for the longest time makes room. The cache also leaves 5 % of its disk free, or 10 GiB if that is less, and shrinks below its limit if other programs need the space.

`df` shows the disk that holds the Space's local store and counts the cache as free. A file that you change is kept on the disk outside the cache until 10 minutes after its last change is stored in the bucket. Then its content moves to the cache, and is fetched again when it is needed after that. If the disk fills up, files that are stored in the bucket make room at once. If that is not enough, writes fail with [`No space left on device`](troubleshooting.md#no-space-left-on-device-inside-a-space), and files can still be read.

### Memory of `kleya-spaced`

With a full checkout of 100,000 files on each of ten busy hosts, `kleya-spaced` used up to 1.4 GB of memory. On Linux, Kleya starts it with `MALLOC_ARENA_MAX=4`, because it can otherwise grow to 5 to 6 GB on a machine with many processors. To use another value, set the variable before `kleya space mount` starts the daemon. A Node that was launched with an earlier release does not have this limit. Launch it again, or run `sudo systemctl edit kleya-spaced@.service` there and add both of these lines, above the comment that says that everything below it will be discarded:

```ini
[Service]
Environment=MALLOC_ARENA_MAX=4
```

The limit takes effect when the daemon of the Space next starts. A different value for a Node is set in the same way.

### Epoch fencing (`ExitCode::75`) & `ws/.quarantine/`

**Exit code `75` means that another host has taken over your workspace** (`kleya space ws attach <space> <ws> --takeover`). Your edits are not lost. This is what happens on the host that held it before:

1. `kleya-spaced` notices it at its next check or flush. The workspace becomes read-only, and commands for it exit `75`.
2. Edits that were not stored yet are kept in **quarantine**, a read-only folder:
   ```text
   <mountpoint>/ws/.quarantine/<ws>@epoch-<N>/
   ```
   This includes edits made while `kleya-spaced` finds the other host. They are stored in the bucket before the other host's version appears in `ws/<ws>/`. If you had no unstored edits, there may be no quarantine. `ws/<ws>/` then shows the other host's version.
3. The quarantine stays, on this host and in the bucket, also after an unmount or a restart, until you delete it.
4. Every `kleya space mount`, `ws attach` and `attach` names the quarantines of that host that you have not restored, with the command that brings each back. `kleya space status` does too.

The quarantine always has every edit that was not stored in the workspace before the other host took it. Files without such edits can be only references to the last snapshot that your host stored, which the other host started from. They are certain to be readable only if your host published its quarantine record within 17 hours of that snapshot being replaced, because [garbage collection](#garbage-collection-unmounting-and-daemon-lifecycle) may remove them later.

#### Getting edits back from a quarantine

```bash
# Quarantines of all hosts, also of one that is gone
kleya space quarantine list work

# Take the workspace back, or attach another one
kleya space ws attach work main --takeover

# See what would happen to each file, then restore
kleya space quarantine restore work main@epoch-3 --dry-run
kleya space quarantine restore work main@epoch-3

# Delete it once you have what you need (asks first)
kleya space quarantine delete work main@epoch-3
```

`restore` brings back only the files that were edited, and never replaces newer work:

- A file goes to its path if the workspace has nothing there, or still has the version that the edit started from.
- Otherwise the present file stays, and yours is put beside it as `<file>.conflict-<host>`. Compare the two and delete the copy.
- Files that you had deleted are named, and stay.
- On the host where you made the edits, they are read from its disk. Another host reads them from the bucket. If it takes long, `restore` says how far it is.
- If a program has a file open that `restore` replaces and still writes to it within 10 minutes, its version gets the path back, and the restored one is put beside it.

Restore into another workspace with `--ws <WS>` if you want to look at the edits on their own. A workspace without the other files then gets only those that were edited.

**Commits:** The branch, the index and `HEAD` of the workspace stay as they are. If the quarantine has commits, you find them in `repo/` below `space/main@epoch-3/`, for example `git log space/main@epoch-3/head`. Merge or cherry-pick what you need. Artifacts of another host are in `artifacts/.ws/main@epoch-3/`.

To restore the edits of another host, give its first characters from the list with `--host`. Any host that holds a workspace can do this. To delete the quarantine of another host, your grant has to be [for the whole Space](#what-a-node-may-change). The other host may still have its own copy, but files there that it did not edit can become unreadable.

Deleting a quarantine also deletes the refs and artifacts below its name, and ignored files in `ws/.quarantine/`, which only this host has. Files and branches that you have made from them stay. In a script, `delete --yes` therefore stops if some of the commits are in no branch of this host, if this host lacks a tag, or if an artifact is not in `artifacts/` and stored. `restore` shows no tags. The message names each with its object, so after a `restore` you can make it with `git -C repo/.git update-ref refs/tags/<tag> <object>`. Add `--discard-commits` if you do not need them.

See [Troubleshooting — Exit code 75 (`LeaseFenced`) recovery](troubleshooting.md#exit-code-75-leasefenced-recovery) for step-by-step recovery commands.

## Checking and repairing stored records

`kleya space recover` checks every signed record in the bucket, and that the data each one names is still there. It repairs what hosts refuse and workspaces that have lost data. It uses the root key, so run it on the machine where you ran `kleya space init`. The Space need not be mounted.

```bash
# Check only. Exits 0 if every record passes, 1 if any fails
kleya space recover work

# Accept a bucket whose objects were copied from another one
kleya space recover work --copied

# Repair one workspace whose lease hosts refuse or whose stored files are incomplete
kleya space recover work --ws agent-1

# Repair the shared branches, artifacts and files
kleya space recover work --shared
```

All repairs ask first and need a terminal. If there is nothing to repair, they change nothing.

Use `--copied` only for a bucket that you have copied or restored. For the time of the copy it relies on the time that each record gives for itself, which a former member who can still write to the bucket could choose.

Each host remembers the newest lease it has accepted for each workspace, and the newest record of the shared data. If the bucket later has an older one or none, the host refuses it, keeps your local edits, and prints a command with `--mark`. Copy that command as it stands to the machine with the root key. Run it before the next `kleya space gc`, which may delete the snapshot that is to be restored.

### Repairing one workspace

`kleya space recover work --ws agent-1` changes nothing if the workspace is in order. Otherwise it says what is wrong, which snapshot it would restore and who wrote it, and asks:

```text
lease of workspace 'agent-1' fails: incomplete
2 files are lost from its snapshot of 2026-12-20 14:02 UTC (epoch 7):
  repo/src/main.rs
  repo/data/input.bin
recover workspace 'agent-1' in Space 'work' from the snapshot of 2026-12-20 09:15 UTC (epoch 6, written by 3f9c…e1)? Later changes are not kept. [y/N]
```

- **It restores only a snapshot whose data is all there.** Changes made after that snapshot are lost, so first copy what you still need from any host that has the workspace mounted, then unmount it there.
- **If the question names a newer complete snapshot**, a later flush was stored but never became current, or the mark is out of date. To use it, answer no and run the command again with the `--mark` that is printed, exactly as printed.
- **If no complete snapshot is left**, the command lists the lost files, changes nothing and exits `1`. With `--accept-loss` it takes the marked or current snapshot if that can be read, otherwise the newest one that can, and restores it without the lost files. It still asks first. Use this too if the newer changes matter more to you than the lost files. If a part of the list of a workspace's commits and artifacts is damaged, nobody can name all that is lost with it. The command then says so and gives the number of missing parts.
- **If the bucket changes while the question is open**, the repair is not made and the command exits `74`. Run it again.

The next `kleya space gc` may delete the snapshot that was replaced. Copy out what you still want before you run it.

The check downloads no file content, but reads the header of every packlet: about 262,000 requests for 1 TiB, and three times that for a repair.

### Repairing shared data

**First mount the Space on a host that had it before, with access to the whole Space.** Such a host stores what it has again by itself, and usually nothing is lost. Look at the `shared` line of `kleya space status` there.

If there is no such host, run `kleya space recover work --shared` on the machine with the root key. It repairs two records together: `union-cas` (commits, `jj` operations and artifacts) and `coord` (branches, tags and `shared/`). It works like the repair of a workspace: it says what fails, what is lost and which snapshots it would restore, and asks. `--accept-loss` restores what can be read. A branch whose commits are lost is then not shown on any host, and `status` names it. What hosts that are limited to workspaces have committed is stored with their workspaces, and is not affected.

A host that has newer data stores it again once it is mounted.

### Moving a Space to another bucket

Copying objects gives them a new modification time, so hosts refuse them until you accept the copy.

1. Stop all writers. Run `kleya space recover work` on the old bucket. Repair each lease it reports with `--ws` and records under `roots/` with `--shared`, and delete every other object it reports.
2. Create the new bucket without access for former members, and copy the objects. Outside `snapshots/` and `packlets/`, use single-request copies: an object copied in parts is refused.
3. Set `bucket`, and `prefix`, `endpoint_url` and `region` if they change, in `~/.config/kleya/spaces/work.json`.
4. Run `kleya space recover work --copied`, then mount or attach the Space again on each host.

All objects must have been copied within seven days. S3 replication keeps the original times and needs no recovery.

## Update the hosts of a Space

A Space records which **format** its shared data has: the branches, `jj` operations, artifacts and `shared/` that all hosts store together. A newer version of Kleya can raise it. A host whose `kleya-spaced` is older than the format is **outdated**.

**Update in this order:**

1. The machine with the root key, with [`kleya update`](getting-started.md#6-update-kleya). It gives all others their access, so they cannot be newer than it is.
2. Every other host. Update it, then unmount the Space there and mount it again: an open Space goes on with the old program until then. For a Node, run these three commands after [`kleya node update`](getting-started.md#6-update-kleya), the first one with the version that your machine has now, and the last one with the options that it had before:
   ```bash
   kleya node exec dev -- kleya update --yes --version <VERSION>
   kleya node exec dev -- kleya space unmount work
   kleya space attach work --node dev --ws agent-1
   ```

The first newer host that you mount or attach raises the format. You do not have to do anything for that, and it cannot be lowered again.

**What happens on an outdated host.** Nothing is lost there:

- Your workspaces go on. Edits are stored, leases are renewed, and your commits reach the other hosts at [`refs/space/<ws>/`](#commits-of-other-hosts).
- Shared branches, artifacts and `shared/` stay as they were. The host takes nothing new from others and stores nothing for them. What you change there waits on the host, and is shared once it is updated. A branch that another host has moved meanwhile is [kept twice](#branches-that-all-hosts-share), as after working offline.
- It cannot take over a workspace, restore a quarantine of another host, or take a new [claim](#claiming-tasks-in-sharedclaims).

`kleya space members work` on the machine with the root key shows the build and format of every host, and `outdated` behind those that are too old. `kleya space status` on such a host shows `state=outdated` for the shared data, with the commands that help. [`kleya status`](cli-reference.md#kleya-status) shows it as a problem, for all hosts at once.

**A host with `v0.1.0-rc.9` or older does not notice** that it is outdated, and can damage shared branches of newer hosts. `kleya` gives it no new access once the format was raised, but a host that is mounted at that time goes on until its grant expires. So update all hosts together, or [end the access](#removing-a-member) of one that you cannot update.

## Garbage collection, unmounting, and daemon lifecycle

```bash
# Preview unreachable S3 snapshots and .spack packlets without deleting anything
kleya space gc work --dry-run

# Reclaim S3 objects that nothing has referenced for 24 hours, and claims that ended long ago
kleya space gc work

# Flush dirty snapshots, release S3 leases, and unmount
kleya space unmount work

# Unmount without a connection, or although programs use the directory; unstored edits are kept
kleya space unmount work --offline
kleya space unmount work --force

# See what is stored on this host only, also when nothing is mounted
kleya space status work

# Delete the local store, with edits that are stored nowhere else (asks first)
kleya space unmount work --discard

# Inspect or stop the per-Space kleya-spaced daemon directly
kleya space daemon status work
kleya space daemon stop work
```

You can run `gc` while workspaces are in use. It keeps every object that is less than 24 hours old, so space is not freed at once; `retained_recent` in its output counts them. [Claims](#claiming-tasks-in-sharedclaims) that have ended are deleted once their record is 30 days old, and `expired_claims` counts those. One run may take up to four hours.

If a stored record or snapshot cannot be read or accepted, `gc` stops with exit `74` and deletes nothing more. So does `--dry-run`. Run [`kleya space recover`](#checking-and-repairing-stored-records) to see what fails.

**Do not add a bucket lifecycle rule that expires objects under the Space's prefix.** Workspaces keep using old objects for as long as their files do not change.

`kleya space unmount` and `kleya space daemon stop` first unmount the directory, so that everything your programs wrote is included, and then flush every workspace.

- **The mountpoint is busy.** The command exits `74` and nothing has changed: the Space is mounted and writable. End the programs that use the directory and repeat the command.
- **Files lack something that programs have written.** The command exits `74` once, [names the files](troubleshooting.md#lack-something-that-programs-have-written-exit-74), and nothing has changed. Write them again and repeat the command.
- **The flush fails.** The command exits `74`. The Space is no longer mounted, but keeps its leases and your edits. Fix the cause and repeat the command, or run `kleya space mount` again to reach the files.
- **Another host has taken a workspace.** The command exits `75`. Your version of the workspace is in quarantine. Run `kleya space mount` again to reach it, as described in [recovery](troubleshooting.md#exit-code-75-leasefenced-recovery).

`--force` unmounts a busy directory and stores what it can. Use it only after the plain command has failed: programs that still use the mount get an error, and what they wrote in the last moment can be lost. One that has left a file open can hang when it next uses that file: end it with `kill -9`. `--offline` stores nothing in the bucket.

### What stays on a host

Edits are [stored in the bucket](#when-edits-are-stored) soon after you make them. Until then they are only in an encrypted **local store** on the host. Kleya deletes that store when everything in it is in the bucket, and keeps it otherwise: after `--force` or `--offline`, when `kleya-spaced` is stopped or killed, and when the host restarts. It also keeps a store with edits in [quarantine](#epoch-fencing-exitcode75--wsquarantine), until you have [deleted](#getting-edits-back-from-a-quarantine) the last one. `kleya space unmount` then says on stderr what is kept.

**Mount the Space again to go on**, with the same command as before. Your edits are there again, and each workspace continues where it was. If another host has taken a workspace meanwhile, your edits go to [quarantine](#epoch-fencing-exitcode75--wsquarantine). On a launched Node, use `kleya space attach work --node dev` with the `--ws` of each workspace that it had.

`kleya space status work` shows each workspace as `clean`, `pending`, `flushing`, `failing`, `paused`, `fenced` or `suspended`, with the number and size of files that are not stored. Without a running daemon it says whether a store is kept and whether that may have edits that are stored nowhere else.

**Commits, artifacts and `shared/` are stored too**, by a host [with access to the whole Space](#branches-that-all-hosts-share) even if it holds no workspace. A host that is limited to workspaces stores its commits, branches and artifacts with the next flush of a workspace that it holds, and [other hosts see them](#commits-of-other-hosts). Its tags go to the next host that attaches the workspace, and to no other. Stashes and Git settings stay on every host. If something is on this host only, the local store is kept after every unmount, `status` lists the directory as `unpublished`, and `ws release` warns about `repo/`. `kleya terminate` names it, because it is lost with the Node.

**To delete a store**, run `kleya space unmount work --discard`. It stores what it can, says what would be lost and asks. It deletes whatever is on this host only, so rescue that first. Apart from terminating a Node and [`kleya space quarantine delete`](#getting-edits-back-from-a-quarantine), nothing else deletes edits that are stored nowhere else.

**After a power failure**, or a crash of the operating system, everything is there that a program has synced with `fsync`, as `git` and `jj` do, and every file that was created, renamed or removed. What was written last without a sync can be lost, as on a local disk. This was tested with ext4 and XFS on Linux, and not on macOS. The same is true if `kleya-spaced` crashes or is killed. Each of these waits for the disk, so work that creates very many small files, such as the checkout of a large repository, depends on how fast the disk syncs. If the disk reports an error while Kleya syncs, writes to the Space fail until you [mount it again](troubleshooting.md#every-write-to-a-space-fails-with-inputoutput-error).

### Put the local store on another disk

The local store has the chunk cache and every edit that is not in the bucket yet, so it can grow large. It is in `~/.config/kleya/spaces/<name>/` unless you name another directory in `~/.config/kleya/config.toml`:

```toml
[spaces]
# For all Spaces. Each gets a directory of its own in it, such as /Volumes/usb/kleya/work.
store_dir = "/Volumes/usb/kleya"

[spaces.docs]
# For the Space "docs" alone.
store_dir = "~/kleya-stores"
```

Create the directory yourself, and mount the Space. Kleya creates only the directory of the Space in it, so that a mistyped path or a disk that is not connected makes no store on the wrong disk. The disk must have APFS on macOS, and ext4 or XFS on Linux. FAT, exFAT, network file systems and `tmpfs` are refused, because the store relies on what they lack. The rest of what Kleya keeps for a Space, such as its lock and its keys, stays in `~/.config/kleya/spaces/`.

**To move a store that exists,** change the line, unmount the Space and run `kleya space store move`. It takes no path, because the line names the place. To go back to the default place, remove the line and do the same.

```bash
kleya space unmount work --offline
kleya space store move work
kleya space mount work
```

Edits that are not in the bucket move with the store, also stashes and quarantines, so `--offline` loses nothing. Kleya copies the store, reads the copy back from the disk and compares it, and deletes the old store only then. The new disk needs room for the whole store without its chunk cache, which is fetched again. If the command is interrupted or the computer crashes, one whole store is left and counts. Repeat the command to finish. If the Space is still mounted, the command exits `2` and shows the three commands with the options of your mount.

**Changing the line alone does not move a store.** Kleya remembers where the store is. If the configuration names another place, or no longer names one, `kleya space mount` exits `2`, names both places and changes nothing. If the Space is mounted and you only renew its grant, the command prints the same and renews it. `kleya space status` shows the place as `store_dir=`, and `configured_store_dir=` beside it if the two differ. Without a store, for example after a clean `kleya space unmount`, the next mount makes one at the place that the line names.

**Connect the disk before you mount.** If it is not there, every command says so and nothing is created elsewhere. If it has another path now, change `store_dir` to that path. If it is lost, `kleya space unmount work --discard` gives the store up, with every edit that was only there. If you unplug the disk while the Space is mounted, programs get `Input/output error`. Connect it, run `kleya space unmount work --offline`, and mount again.

**Who can read the disk.** File contents, names and attributes are encrypted. The name and ID of the Space, and the number, sizes and times of the encrypted files, are not. macOS lets every user of the Mac change the files on an external disk unless you turn ownership on, and `mount` tells you when that is so. The others still cannot read what is encrypted, but they can delete it, with edits that are nowhere else. `sudo diskutil enableOwnership /Volumes/usb` changes that.

**On a Node**, the line belongs in `~/.config/kleya/config.toml` of the Node, not of your own machine, and counts only after a command there. For an instance volume at `/mnt/fast`, for example:

1. In `kleya connect`, create a directory such as `/mnt/fast/kleya` that belongs to the user of the daemons, and name it as `store_dir` in that file.
2. If the Space is attached, run `kleya space unmount <name> --offline` there. Then run `kleya space store move <name>`, also if the Space was never attached on this Node.
3. Attach the Space from your machine, again if it was attached before.

What is on an instance volume is lost when the instance is stopped, with every edit that is not in the bucket. The Space then says that its store is not there, and `kleya space unmount <name> --discard` on the Node gives it up.

### When the grant expires

A mounted Space is unmounted when its grant expires, after 24 hours unless `--grant-ttl-hours` said otherwise, even if programs are using it. The keys are removed from memory. Edits that were not flushed stay encrypted on the host.

What programs have written shortly before is saved on the host first. In that time, up to 45 seconds, files of the Space can no longer be read, creating, renaming and removing files in `shared/` can fail with `Input/output error`, and `kleya space mount` asks you to repeat it. Changes in `shared/` that were not stored yet are stored after the next mount. If something could not be saved, `kleya space status` and the next `kleya space mount` say `not all that programs had written to ... was stored when the grant ended`. Then check the files that you wrote last. You avoid all this by mounting the Space again before the grant expires.

[`kleya status`](nodes.md#see-how-all-nodes-are) shows for every Space on this host and on your Nodes how long its access lasts, and names it as a problem from two hours before the end.

To go on, mount the Space again with the same `--mountpoint`. For a Node, name every workspace that it had, or repeat `--shared-write`:

```bash
kleya space mount work
# or, for a Space on a Node
kleya space attach work --node dev --ws agent-1 --ws agent-2
```

The edits of a workspace that you do not name stay on the Node, and are read-only until you do.

Your edits are there again, also if `kleya-spaced` was stopped or the host restarted meanwhile. Without a grant they cannot be stored, so `kleya space unmount` refuses such a Space while it may have any. With `--force` or `--offline` it ends the daemon and [keeps the edits](#what-stays-on-a-host).

A mounted Space keeps running the `kleya-spaced` it was mounted with. When you update `kleyad` to a release whose notes ask for it, Spaces that were already mounted keep working locally and through S3, but peers cannot fetch from them until you unmount them and mount them again.

The same happens when the owner [revokes the host](#removing-a-member). Only a new grant from the owner helps then. The workspaces have been released meanwhile, so when the Space is mounted again, edits that were not flushed go to [quarantine](#epoch-fencing-exitcode75--wsquarantine).
