# 09 — Host Files

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Kleya maintainers · **Scope:** spaces

**Read first:** [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) and [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md).

Host files are packages and build files that tools keep on the disk of the host while the project itself is in the mount. They can be made again from the project, are never uploaded, and are not encrypted. Losing them costs an install or a build.

`kleya-spaced` creates and deletes their directories, and `kleya space exec` lets pnpm, uv and Cargo use them.

---

## Responsibilities

1. Give pnpm, uv and Cargo a directory outside the mount, for programs under `kleya space exec`.
2. Leave every choice of the project and the user in force, and delete nothing of theirs without a word.
3. Keep the files of one workspace apart from those of another.
4. Delete the files when the workspace leaves the host, and show until then what they take.

---

## Directory

```text
$XDG_CACHE_HOME/kleya/workspaces/<space_id>/<ws>/    # default below ~/.cache, mode 0700
├── pnpm/                 # store of pnpm, with the installed packages in v*/links/
├── uv/                   # cache of uv, with the environments in environments-v*/
├── cargo/<xx>/<hash>/    # intermediate files of one Cargo workspace
└── config/uv/uv.toml     # written by kleya-spaced
```

- `kleya-spaced` creates it for the first `exec-env` that asks for host files, in a workspace that this host has mounted, holds, and may change by its grant. `$XDG_CACHE_HOME` is that of the daemon, and counts only if it is an absolute path.
- The directory for caches itself may be a link or have links in its path. It must belong to this user or to root, and must not be writable by every user, unless it has the sticky bit.
- Each part of the path from `kleya/` on is created with mode `0700`, or must be a directory of this user, not a link, and gets that mode.
- A path inside a mounted Space or inside a [local copy](08-local-copy.md) is refused, because the files would be stored for everybody who reads that Space. So is a volume that ignores who owns a file, as macOS can be told to do for an external disk. A volume that other hosts can use too, such as a home directory on NFS, is refused as well: hosts do not see each other's locks there, and one would delete what programs of another are using. `$XDG_CACHE_HOME` can then name a directory on a local disk. A directory in which the local store or the state of this host lies is never used and never deleted, also if the store is moved there while the directory is in use. No store can be [placed](05-loopback-nfs-and-recovery.md#place-of-the-local-store) in the directory of any Space, because the daemon of that Space would delete it.
- `store_dir` moves the local store and not this directory, which `$XDG_CACHE_HOME` alone moves.
- If the directory cannot be used, the answer has the reason in place of a path. `exec` then sets no variables, says why and starts the program all the same. Creating it takes at most 5 s, so a volume that hangs keeps no program from starting. At most `HOST_FILES_TURNS_MAX` (4) requests wait for the disk at a time, so that they cannot use up the threads of the daemon.
- `uv.toml` is written by a rename, for each `exec-env` that asks for host files and finds other content. If it is there already, a full disk does not matter.
- The store and what is installed from it are on one file system, so tools make hard links and store each file once.
- `kleya/workspaces/` is never deleted. A program that goes on after a [deletion](#lifetime-and-disk-space) can make its directories again with an ordinary mode, and other users still cannot enter them.
- **One directory for each workspace.** Tools reuse what an install script has built. With a common directory, what one workspace has built would run in the others without a further step. A new workspace therefore downloads its packages again, which takes seconds.
- **One daemon.** The daemon that uses the directory of a Space holds a lock on it (`flock`). A second one of the same Space, with another state directory, creates and deletes nothing there. A daemon that ends gives the lock up before its last deletion, and then takes it only to change names.

---

## Settings of the tools

| Tool | What `exec` sets | Needed version | Older versions |
|---|---|---|---|
| uv | `XDG_CONFIG_DIRS`, with `config/` of the directory added at the end | 0.11.25 | `exec` sets nothing |
| pnpm | `PNPM_CONFIG_VIRTUAL_STORE_TYPE=global`, `PNPM_CONFIG_STORE_DIR`, `PNPM_CONFIG_CACHE_DIR` | 11.23 | pnpm 11.0 to 11.22 do not know the first one and install into the mount as before. pnpm 9 and 10 ignore both |
| Cargo | `CARGO_BUILD_BUILD_DIR`, ending in `cargo/{workspace-path-hash}` | 1.91 | Ignore it and build in `target/` as before |

`exec` also exports the path of the directory as `KLEYA_HOST_DIR`. A project can put other files there, such as an environment of `python -m venv`.

**The look.** The variables of pnpm and Cargo override the files of the project and of the user, and `cache-dir` in such a file would move the environments of uv to a place that Kleya does not delete. So `exec` reads these files first. If one of them makes a choice in the table, `exec` sets nothing for this tool, in all projects of the workspace:

| Tool | Files | What counts as a choice |
|---|---|---|
| pnpm | `pnpm-workspace.yaml`; of the user `config.yaml` | `virtualStoreType`, `enableGlobalVirtualStore`, `globalVirtualStoreDir`, `virtualStoreDir`, `storeDir`, `cacheDir` |
| uv | `uv.toml`, `[tool.uv]` in `pyproject.toml`; of the user `uv.toml` | `cache-dir` |
| Cargo | `.cargo/config.toml`, `.cargo/config`; of the user the same names in `$CARGO_HOME` | `build-dir` or `target-dir` under `[build]`, any `include`, and under `[env]` one of the variables of Cargo below |

- `exec` reads the files that the workspace tracks, and those in the start directory and all directories above it, up to `/`, because the tools look there too. Settings that are not tracked count also beside a tracked lock file. With a Git worktree it lists the tracked ones with `git --git-dir=<mountpoint>/repo/.git/worktrees/<ws> -c core.fsmonitor=false ls-files -z`, and with `jj` alone with `jj --ignore-working-copy file list`, both without the `GIT_*` variables of the caller. Without either, no file is tracked. It never uses the file `.git` of the workspace, which another host can have written and which could name a repository whose settings start a program. `GIT_NO_LAZY_FETCH` and an empty `GIT_ALLOW_PROTOCOL` keep Git from fetching objects that a partial clone lacks, which it does with a program that the repository names.
- The files of the user are where the tool looks for them: `PNPM_CONFIG_HOME`, `XDG_CONFIG_HOME` and `HOME` of the caller count, and on macOS the directory of pnpm is `~/Library/Preferences/pnpm`. pnpm 11 and 12.0 do not know the first and read the other directory, so both count. For Cargo it is `CARGO_HOME`, or else `.cargo` in `HOME`.
- Only regular files are read, without waiting for a pipe. A link in the last part of the path is followed only for a file of the user, because tools that manage such files make links, and for one of Cargo above the mount, which `~/.cargo` often is. If `.cargo/config` and `.cargo/config.toml` are one file by a link between them, as Cargo recommends for old versions, it is read once. A directory of the workspace that is a link is not followed either. A file that is something else, is larger than `HOST_FILES_SETTINGS_BYTES_MAX` or cannot be parsed counts as a doubt, and so do more than `HOST_FILES_PROJECT_FILES_MAX` files, more than 512 directories with a tracked settings or lock file of the tool (for Cargo, with a `Cargo.lock`), a list of tracked files that cannot be had, and a look that takes longer than `HOST_FILES_LOOK_TIMEOUT_MS`. In doubt, `exec` sets nothing for the tool, and stderr has one line with the tool and the reason.
- **Build scripts of Cargo.** A build script that starts Cargo for its own workspace [would wait for ever](#what-does-not-work). So `exec` reads each `Cargo.toml` that the workspace tracks, those in the start directory and above it in the workspace, and those below the start directory that are new, which `git ls-files --others --exclude-standard` lists. From each it takes the build scripts as Cargo does: `package.build`, which can be a path or a list, or else `build.rs`. Cargo has no inheritance for that field. One of these is a doubt about Cargo, and stderr names the file:
  - A script has the word `"cargo"` or `"CARGO"` in quotes together with a command that builds or a target directory. `"rustc"` and `"rustdoc"` do not count where a script starts them as programs, as many do to ask for the version.
  - The crate of a script has a crate under `build-dependencies` that builds with Cargo and leaves the variable in its environment: `artifact-dependency`, `aya-build`, `cargo-near-build`, `contract-build`, `cuda_builder`, `escargot`, `ptx-builder`, `sp1-build`, `sp1-helper`, `spirv-builder`, `test-binary` or `test-cdylib`. It counts for every platform, under another name (`package = "…"`), and inherited from `[workspace.dependencies]`.
  - It has `cbindgen`, and the script has the word `expand` or reads another file than `cbindgen.toml`, which can follow the name of a directory, or `cbindgen.toml` beside `Cargo.toml` names crates under `parse.expand`. Otherwise `cbindgen` runs only `cargo metadata`.
  - There are more than 512 build scripts or more than 2,048 `Cargo.toml`, a file that cannot be read, a script outside the workspace, no list of new files within a quarter of `HOST_FILES_LOOK_TIMEOUT_MS`, or not all of the files read within half of it and within three quarters from the begin of the look on. Only Cargo is then left alone, and not the other tools. Without a list of new files, stderr says so only if the project has a `Cargo.toml` that is tracked, or one in the start directory or above it.

  A script that names `CARGO_BUILD_BUILD_DIR` takes care of it and is no doubt, also with one of these crates. Only text is read, and nothing is built for that. A script that builds another workspace or profile is not told apart, and costs only the speed. A `Cargo.toml` that cannot be parsed is one that Cargo refuses too, such as a template, so only a `build.rs` beside it counts.
- An interrupt during the look ends `exec` with exit code `10`, and the program is not started.
- `exec` starts `git`, `jj` and `uv` only for the look, and none from a relative directory of `PATH` from inside a mounted Space, where another host can have put it, or from the host files of any workspace, where a project decides what is installed. A link that is in one of these places counts like a program there, wherever it leads. A `git` or `jj` there is passed over, and a `uv` there is a doubt about uv. They are started in `/`, with `PWD` set to it: a version manager in their place takes its choice, and even the path of a program, from a file in the current directory.

**Variables of the caller.** One that is set stays as it is, and `exec` then sets nothing for this tool. The same goes for one that the Space sets with its [credentials](04-mesh-and-credentials.md#space-attached-credentials-and-identities):

| Tool | Variables |
|---|---|
| pnpm | `PNPM_CONFIG_VIRTUAL_STORE_TYPE`, `_ENABLE_GLOBAL_VIRTUAL_STORE`, `_GLOBAL_VIRTUAL_STORE_DIR`, `_VIRTUAL_STORE_DIR`, `_STORE_DIR` and `_CACHE_DIR`, in upper or lower case |
| uv | `UV_PREVIEW`, `UV_NO_PREVIEW`, `UV_PREVIEW_FEATURES`, `UV_CACHE_DIR`, `UV_CONFIG_FILE` |
| Cargo | `CARGO_BUILD_BUILD_DIR`, `CARGO_BUILD_TARGET_DIR`, `CARGO_TARGET_DIR` |

An `exec` inside another one first takes back what the outer one has set, and then decides anew, also with `--no-host-files`. The outer one names its variables in `KLEYA_HOST_VARIABLES`. One of them counts as set by the caller if it no longer has the value that `exec` gives it for the outer `KLEYA_HOST_DIR`. Of `XDG_CONFIG_DIRS` only the entry of Kleya is removed.

**What the look does not see.** It is made once, when `exec` starts. A file that is written, cloned or checked out later counts from the next `exec` on, a build script too. So does a settings file that is not tracked and lies below the start directory without a tracked lock file. Until then the variables of pnpm and Cargo win over it. Options on the command line win, except in pnpm 12.0 to 12.7, which puts the variable above `--config.virtualStoreType`: `--config.virtualStoreType=project` and `--store-dir` of pnpm, `--config 'build.build-dir="target"'` of Cargo, `--no-preview` and `--cache-dir` of uv. `--target-dir` of Cargo, and `CARGO_TARGET_DIR` that is set inside, move only the finished programs.

**uv.** The file has `preview-features = ["centralized-project-envs"]` and `cache-dir`. uv reads it as the configuration of the system, which ranks below that of the user, of the project, of variables and of options. So a choice of preview features wins whenever it is made: if the user or a project has `preview-features` or `preview = false`, that counts alone and unchanged. The environment is then a directory in the mount again, unless the list names `centralized-project-envs` too.

- `XDG_CONFIG_DIRS` keeps its entries, or gets `/etc/xdg` first if it had none, so other programs find what they found before. Empty entries are left out, because uv 0.11.25 reads nothing after one.
- uv reads only the first system configuration that it finds. If the host has one, in a directory of `XDG_CONFIG_DIRS` or at `/etc/uv/uv.toml`, `exec` leaves uv alone.
- uv before 0.11.22 ends with an error at a file that has `preview-features`, for every command that reads settings, and up to 0.11.24 it warns each time. So `exec` runs `uv --version` for each `uv` in the directories of `PATH`, because a login shell can change their order. It leaves uv alone if there is none, or if one is older than 0.11.25 or gives no version. A line on stderr says so if the workspace has a `pyproject.toml` or `uv.toml`. If `uv.toml` of Kleya is missing, as with a `kleya-spaced` that does not write it, uv is left alone too.
- A `uv` that `exec` cannot see can still be too old, such as one that a project installs into its own `.venv`, or one that a version manager chooses for the project. It fails with ``Failed to parse: `…/config/uv/uv.toml` ``. `--no-host-files`, or `UV_NO_CONFIG=1` for this one command, helps.

**pnpm.** Its cache goes with its store, because `pnpm dlx` keeps links from the first into the second for a day: without that, pnpm 11 ended with an error after an unmount, also outside `exec`. A `.npmrc` and the field `pnpm` in `package.json` are no choice, because pnpm 11 and later do not read these settings there. A hook `updateConfig` of the project wins over the variables by itself. `nodeLinker: hoisted` makes no links, so `node_modules/` is then in the mount as before. The variable `CI` changes nothing.

**Cargo.** Only the build directory moves. Finished programs, libraries, examples, documentation and `.crate` files stay in `target/`, where scripts look for them. A project or user with a `target-dir` of their own has decided where build files go, so `exec` does not move part of them elsewhere. A wrapper of the compiler, such as `sccache`, is no choice and works as before.

- **`exec` does not start Cargo,** not even for its version, because a toolchain that a project names could be downloaded and started for that.
- **One directory for each project.** Cargo puts a hash of the real path of the root `Cargo.toml` in the place of `{workspace-path-hash}`. Members share the directory of their root, and two projects with crates of the same name do not touch each other's files. A copy of a project at a new path, as `cargo mutants` makes them, leaves a directory of its own until the deletion.
- **The directory is locked** for each profile and target while Cargo builds, so a second build of the same project waits, also with a `--target-dir` of its own, as editors and `cargo llvm-cov` use it. In the mount Cargo on Linux locks nothing, because it takes no locks on NFS.
- **Finished programs are copied** into `target/`, because a hard link cannot lead to another disk. Cargo does so at the end of each build, also of one that has nothing to compile, so their modification time changes each time.
- **`cargo clean`** deletes `target/` and the build directory of this project. Under `--no-host-files` it knows only `target/`.
- **Another toolchain** has other hashes and finds its own files again after a change back. The files of the old one stay until `cargo clean` or the deletion.
- **A brace** in the path of the directory means something else to Cargo and would end each build with an error. `exec` then leaves Cargo alone and says why.
- **On a full disk** a build ends with the error of the compiler or linker, and the next one goes on where there is room again.

**Switching it off:**

| For | How |
|---|---|
| One command or shell | `kleya space exec --no-host-files` |
| A project | pnpm: `virtualStoreType: project` in `pnpm-workspace.yaml`. uv: `preview-features = []` under `[tool.uv]`, or the list that is wanted. Cargo: `target-dir = "target"` under `[build]` in `.cargo/config.toml` |
| A Space | `host_files.disabled` in its [`SpaceConfig`](01-domain-model.md#entities), with the names of the tools. A host gets it with its next grant. It is a setting and no protection from a Node, which has the keys of the Space and can write anything to its disk |

The next install or build after that writes into the mount.

---

## Links in the workspace

`.venv` is a link to a directory of uv, and each entry of `node_modules/` is a link into the store of pnpm. Both are [Slice 4](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1), whose rules go by the name and cover links too. No other host ever sees them.

**Before an install deletes something.** With these settings, pnpm and uv replace what an earlier install has put into the mount. uv does so without a word, and so does pnpm 12.0. pnpm 11.23 ends with `ERR_PNPM_ABORTED_REMOVE_MODULES_DIR_NO_TTY` without a terminal, and later versions print a warning while they do it. So `exec` itself looks before it starts the program, and has a line on stderr that names the directories and says how to keep them. It looks at the start directory, those above it in the workspace, and those with a tracked `pnpm-workspace.yaml`, `pnpm-lock.yaml`, `pyproject.toml`, `uv.toml` or `uv.lock`:

| It finds | It says |
|---|---|
| `node_modules/.modules.yaml` with another `storeDir`, or with a `virtualStoreDir` inside `node_modules/`, and pnpm gets its variables | The next install with pnpm 11 or later deletes `node_modules` and installs again. It does not say where, because hoisted packages are in the mount again |
| A directory `.venv` with `pyvenv.cfg` beside a `pyproject.toml` without `managed = false`, and uv will make the environment outside | The next `uv sync` or `uv run` deletes `.venv`. A `.venv` without `pyvenv.cfg` is not deleted by uv |
| Links to packages or an environment that are gone, but not with `nodeLinker: hoisted`, whose packages are files in the mount | How to install them again |

Whether uv makes it outside follows from its settings as uv reads them: those of the nearest directory with a `uv.toml` or `[tool.uv]` alone, then those of the user. `preview-features`, `preview`, `no-cache`, `UV_NO_CACHE`, `UV_NO_CONFIG` and `UV_PROJECT_ENVIRONMENT` count.

`exec` does not name a `node_modules/` or `.venv` elsewhere, such as in a project below the start directory that Git does not track yet, nor a directory that `modulesDir` of pnpm names. It does not name a `.venv` in a member of a uv workspace, which uv leaves alone because the environment is beside the root. Where versions of uv differ about a pattern in `members`, or it has a set of characters such as `[ab]`, `exec` names it all the same.

`exec` deletes, moves and changes nothing itself.

| Situation | What a user sees | What helps |
|---|---|---|
| Another host takes the workspace, or a Mac and a Node take turns | Neither `.venv` nor `node_modules/`, as before | `uv sync`, `pnpm install` |
| The files are gone and the links are left: after an unmount that has kept the local store, a crash, or `scratch clean --host-files` | The line of `exec`, then `Cannot find module`, or `.venv/bin/python: no such file` | uv: `uv sync` or `uv run`. pnpm: `pnpm install`, but 11.23 to 11.27 and 12.0 to 12.6 answer `Already up to date` and repair nothing. Delete `node_modules/` first there |
| `uv cache clean` or `uv cache prune` | The same for `.venv`. Both commands delete all environments | `uv sync` or `uv run` |
| `pnpm store prune` | Nothing. pnpm keeps what registered projects use. While the Space is not mounted, pnpm 12 finds no project and deletes everything | `pnpm install` |
| An older `node_modules/` or `.venv` in the mount | The line of `exec`. The next install, or `pnpm run` from pnpm 11.29 on, deletes the old one, which takes a while for many files. What a user has put into it is gone | `--no-host-files`, or the setting of the project |
| An older `target/` | The first build compiles everything. The old files stay and take space, and `exec` says nothing, because nothing is lost | Delete `target/` |
| The build files are gone, and the programs in `target/` are left | The next build compiles everything and replaces them | Nothing to do |
| Cargo that starts outside `exec`, for example from an editor | It builds everything once more in `target/`, in the mount | Start it through `exec` |
| uv that starts outside `exec` | It uses `.venv` while the link leads somewhere. With a dead link it ends with `File exists` | Delete `.venv` |
| pnpm that starts outside `exec`, for example from an editor | `pnpm install` finds an unexpected store and makes `node_modules/` anew in the mount, and the next one under `exec` moves it back | Start it through `exec` |

If a link cannot be made, uv writes a file `.venv` with the path. The mount supports links, so this does not happen there. uv replaces such a file by a link when it can.

`.venv/` in a `.gitignore` covers directories and not a link, so Git would offer `.venv` for a commit, and `jj` would add it by itself. `info/exclude` of `repo/.git` therefore [names it](02-namespace-and-vcs.md#directory-layout-and-slice-routing).

---

## What does not work

| Tool | What fails | Way out |
|---|---|---|
| pnpm | TypeScript reports `TS2307` for a package that imports what it does not declare | `packageExtensions` in `pnpm-workspace.yaml` |
| pnpm | The same import in an ES module, if `node` is started outside `pnpm run` and `pnpm exec` | The same, or start it through pnpm |
| pnpm | Bundlers, watchers and development servers that do not follow links, or serve only files below the project | Allow `KLEYA_HOST_DIR` in the tool, or `virtualStoreType: project` |
| pnpm, uv | A container that mounts only the workspace finds dead links | Install inside the container, or mount `KLEYA_HOST_DIR` at the same path |
| uv | A `uv` before 0.11.22 that `exec` has not found, see [above](#settings-of-the-tools), fails | `--no-host-files`, or a newer version |
| pnpm | A program that `pnpm add -g` has installed under `exec` stops working at the unmount, because it is a link into the store | `--no-host-files` for this command, or install it outside `exec` |
| uv | `--active` and `UV_PROJECT_ENVIRONMENT` name an environment themselves, and uv puts it there. With `--no-cache`, `UV_NO_CACHE` or `no-cache` it is in the mount | Name a path below `KLEYA_HOST_DIR` |
| Cargo | Scripts that read `target/*/deps`, `target/*/build` or `OUT_DIR` by path, and tests that look for a program beside their own | `CARGO_BIN_EXE_<name>`, or `target-dir = "target"` |
| Cargo | `make` and scripts that compare the modification time of a program in `target/` see a new one after each `cargo build` | `target-dir = "target"` |
| Cargo | A build script that starts Cargo for its own workspace and profile, with another `--target-dir`, if the [look](#settings-of-the-tools) has not recognized it. The build directory is the same for both, and the build stops at `Compiling` for ever. Cargo shows `Blocking waiting for file lock on build directory` only with `-vv`. On Linux, `exec` [says so](#a-build-that-waits-for-itself) | Remove `CARGO_BUILD_BUILD_DIR` from the environment of the inner one, or `target-dir = "target"` |

### A build that waits for itself

The look does not see a script that is written after `exec` has started, one that Git ignores or that is in a repository of its own below the start directory, a new one in a workspace with `jj` alone, a module of a script, one that starts `make` or another program that builds with Cargo, or a crate that is not in the list. So on Linux `exec` notices the wait itself. When it has set the variable for Cargo, it reads `/proc/locks` with every fifth check of the lease, which is every `EXEC_STUCK_LOOK_SECONDS`. It says on stderr that a build waits for ever, with both processes and what to do, if two looks in a row have found the same pair of processes for which all of this is true:

- One waits for a lock (`flock`) that the other holds.
- The one that holds it has started the one that waits, itself or through others, and is the program of `exec` or was started by it.
- The file with the lock is in the directory of Cargo. The one that waits has it open, and its number (inode) is the one in the list. Cargo also holds locks in its home for as long as it builds, and those do not count.

Such a wait has no end, because the first Cargo waits for the script. A second build that takes its turn is no such pair. `exec` says it once and stops nothing. With `--no-watch`, which sessions on a Node have, nobody looks. macOS does not have this file.

**What stays slow.** npm and pip can only write into the project. A project can change to pnpm or uv, install in a copy on the local disk, or make its environment with `python -m venv "$KLEYA_HOST_DIR/venv"`. Kleya does not put a link in the place of `node_modules/` or `.venv`: npm replaces it by a directory, and `python -m venv` refuses it.

---

## Trust and secrecy

**Not encrypted.** Everything in the directory is readable on the disk: packages, also those from private registries, and with Cargo the compiled code of the workspace, with what a build embeds, such as the value of `env!` or a file read with `include_str!`. In the mount, ignored files are encrypted, with a key that exists only in memory.

| Who | Mounted Space | Host files |
|---|---|---|
| Programs of the same user, while the Space is mounted | Read and write everything in it | The same |
| Other users | Nothing | Nothing (`0700`) |
| Root | Refused by the server, but can act as the user | Reads everything |
| Who gets the disk, a snapshot of it or a backup | Encrypted data | Everything that was not deleted, and perhaps traces of what was |

Who cannot accept the last row encrypts the disk of the host, or switches host files off for the Space.

**Between workspaces.** The directories keep one workspace from using by accident what another has installed or built. They do not stop a hostile program, such as an install script or a skill that an agent follows: it runs as the same user and can write to every workspace that this host holds, in the mount and outside. A workspace that must not be influenced belongs on a Node of its own.

**Between hosts.** Nothing from here is uploaded, nothing from another host is put here, and no host serves these files to another one. So a stolen grant gives nothing here. What another host can write is the project. With it, it decides what is installed and built, as before, and whether `exec` leaves a tool alone. `exec` starts nothing that the project names. The names in the path are a `SpaceId` in hexadecimal digits and a checked `WorkspaceName`, neither of which can lead out of the directory.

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

There is no limit, because no tool can work with a part of its files. `kleya space status` shows the size for each workspace and tool, and counts a file with several names once. `exec` warns on stderr if the volume has less free than the [reserve](03-sparse-storage-and-s3.md#local-cache-reclamation), and `kleya space scratch clean <space> --host-files` deletes the directories without an unmount.

---

## Assumptions and open questions

**Assumptions**

- uv calls `centralized-project-envs` a preview, and pnpm calls its global store experimental. Both can change with a release. The versions above were found by trying them, up to uv 0.14.0 and pnpm 12.31.0, and 13.0.0-alpha.0. For Cargo they are 1.90, 1.91, 1.100.1 and 1.101.
- A project states its choice in files that it tracks, or in the start directory or above it.
- Cargo calls the layout of its build directory internal. Kleya does not look into it.

**Decisions**

- *A file for uv, not `UV_PREVIEW_FEATURES`.* **The variable replaces the list of the project.** Its other features would be lost without a word. The file is below everything else. The variable is no safer with an old uv either: 0.9.30 to 0.11.18 refuse it as well.
- *Variables for pnpm, after a look.* **pnpm before 12.23 has no place below the project for this setting.** A pnpm hook file could decide at each install, but pnpm notes its hash in the lockfile of the project.
- *One variable for the virtual store.* **`PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE` is not set.** It would add pnpm 11.0 to 11.22. But with both, `--config.virtualStoreType=project` has no effect in pnpm 11, and pnpm 13 does not read it any more.
- *`CARGO_BUILD_BUILD_DIR`, not `CARGO_TARGET_DIR`.* **Finished programs stay in the mount, encrypted, where scripts expect them.** It was as fast. The price is the build script above that starts Cargo for its own workspace, which `CARGO_TARGET_DIR` would not stop.
- *Look at the locks of the kernel.* **It costs one small file every 10 s, and is never wrong about a build that only takes long.** Time without output says nothing, because a large crate compiles for minutes. Stopping the build is left to the user.
- *Name crates that start Cargo.* **Their source was read, in the version of 2026-12-27.** `risc0-build` and `openvm-build` remove the variables of Cargo, `substrate-wasm-builder` builds a workspace that it writes itself, and `cargo_metadata`, `vergen`, `shadow-rs`, `tauri-build`, `uniffi_build` and `wdk-build` run only `cargo metadata` or `cargo tree`, which take no lock. Leaving Cargo alone for them would cost the speed for nothing.
- *Read build scripts.* **A build that worked must not hang by default.** Cargo has no template that differs between the outer and the inner one: both have the same workspace, profile and environment. A program of Kleya in the place of `cargo` could add `--config`, but is passed over by a path to Cargo, by `$CARGO` and by a login shell. `[env]` in a file of Cargo does reach the inner one, but would also change builds outside `exec`. A lock in the mount would lock nothing, and both would write into one directory at once.
- *When in doubt, nothing.* **A file that cannot be read keeps a tool in the mount.** The tool then works as it does without Kleya, only slower.
- *`exec` tells what will be deleted.* **The tools do not all do it, and some only while they delete.** `exec` repeats the line until the directory is gone, because it does not know who has read it.
- *One directory for each workspace.* **Separate stores, at the price of a second download.** pnpm shares what install scripts have built between all projects of a store.
- *Delete at every end.* **An unmount that keeps the edits does not keep these files.** They are not encrypted, and an install or a build makes them again.
- *No limit.* **Show the size.** Deleting parts would break a project while it is used.
- *A lock on the directory, not on the Space.* **The lock of the daemon is in its state directory, and two daemons can have different ones.** Without another lock, the second would delete at its start what programs of the first are using.
- *No general mechanism in the mount.* **The server creates directories where it is asked to.** A program that has made a directory cannot be given a link, and the tools without a setting of their own do not accept one that is there already.

**Open questions**

- (None at this stage.)
