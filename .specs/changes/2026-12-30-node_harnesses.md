# Change: Choose the harnesses and tools of a Node

**Status:** Accepted · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** nodes, cli, configuration, bootstrap, `kleya`, `kleya-noded`, `kleya-node-aws`

`kleya launch --harness NAME --tool NAME` will say what a new Node gets, and `kleya node install HANDLE NAME...` will add the same to a Node that already runs. Six of the seven harnesses that a Library supports can be chosen, all but Grok Build, whose vendor publishes no digest. If nobody says anything, a Node gets Claude Code, Node.js and `uv`. The first-boot script shrinks to what a Node needs to connect. Everything else becomes a small **block** that `kleya` runs over its own connection once the Node is ready. zsh, Oh My Zsh and tmux go.

This is the first of three documents. [Languages and terminal tools for Nodes](2026-12-30-node_tools.md) lists the blocks that are not harnesses. [One login for each harness](2026-12-30-harness_logins.md) says how a harness gets its login. This one can be built and released without the third. The first two become part of the spec pages together.

---

## Motivation

Today one script of about 100 lines runs on every Node at its first boot, as the user data of the instance. It installs zsh, Oh My Zsh with plugins, tmux, GitHub CLI, Rust, Node.js, Python, `jj`, `uv`, Claude Code, Codex and a terminal definition. Nobody can leave anything out or ask for another harness.

- **Most of it is not used.** Most Nodes run agents without a person at the terminal, and need no prompt theme. Each launch waits for all of it.
- **Any part can break the Node.** If the installer of Claude Code, zsh or Rust fails, the bootstrap ends. The Node never becomes ready, and without SSH nobody can repair it.
- **Vendors' scripts run unchecked.** Those for Rust, `uv` and Claude Code are piped from the network into a shell, in whatever version the vendor has that day.
- **It works only once.** A Node that runs, or a machine that was enrolled by hand, gets nothing from it.

---

## Affected spec pages

| Page | Change |
|---|---|
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | The first boot installs only the base. The tools leave the page |
| `nodes/specs/08-tools-and-harnesses.md` (new) | The blocks: choice, installation, failures, harnesses |
| [`nodes/README.md`](../nodes/README.md) | List the new page |
| [`01-domain-model.md`](../01-domain-model.md) | The identifiers `HarnessId` and `ToolChoice` |
| [`07-error-model.md`](../07-error-model.md) | What `74` means for an installation |
| [`02-cli-surface.md`](../02-cli-surface.md) | `--harness`, `--tool`, `kleya node install` |
| [`03-configuration.md`](../03-configuration.md) | `default_harnesses`, `default_tools`. `install_ghostty_terminfo` goes |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | New step of a launch, its line of progress, and its command when a launch ends early |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya node install` in the table of commands |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | The step in the list of a launch |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | An unknown `TERM`; what to do if a harness is missing |
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Settings that go |
| [`08-testing.md`](../08-testing.md) | Tests of the blocks |

User documentation in the same delivery: [`docs/nodes.md`](../../docs/nodes.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/getting-started.md`](../../docs/getting-started.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/library.md`](../../docs/library.md) (it says that a new Node has `npx` from its first boot), [`docs/e2e-aws.md`](../../docs/e2e-aws.md) (one command uses `zsh`) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md). Some pages name the terminal definition of Ghostty as a part of the bootstrap, which is adjusted: [`00-overview.md`](../00-overview.md) (three lines), [`README.md`](../README.md), [`AGENTS.md`](../../AGENTS.md), [`CONTRIBUTING.md`](../../CONTRIBUTING.md) and [`ONBOARDING.md`](../../ONBOARDING.md).

---

## Proposed changes

### `.specs/nodes/specs/08-tools-and-harnesses.md` (Add new page)

> # 08 — Tools and Harnesses of a Node
>
> A **harness** is a program in which an agent runs, such as Claude Code. A **tool** is anything else that Kleya can install: a language, a command, a terminal definition. Each is one **block**: a small piece of `bash` that installs one thing. `kleya` puts the chosen blocks together into one script and runs it on the Node over `kleya/node/1`, as it runs a job. The Node must be paired and ready.
>
> ## Choosing
>
> ```text
> kleya launch --name dev                                       # claude-code, nodejs, uv
> kleya launch --name dev --harness codex                       # codex, nodejs, uv
> kleya launch --name dev --harness codex --harness claude-code --tool go --tool java@21
> kleya launch --name dev --harness none --tool none            # only the base
> kleya node install dev kiro php                               # add to a Node that runs
> kleya node install dev                                        # add the defaults
> ```
>
> - **Two lists.** `--harness` and `--tool` can be repeated. Each replaces its own list from the configuration, so who names a harness gets exactly the harnesses that they name, and keeps the default tools. `none` stands for an empty list and cannot be combined with another name.
> - **Defaults.** `default_harnesses` and `default_tools` in the [configuration](../03-configuration.md) replace those of Kleya, which are `["claude-code"]` and `["nodejs", "uv"]`.
> - **Names.** Harnesses have the names of a Library: `antigravity`, `claude-code`, `codex`, `kiro`, `omp` and `opencode`. `grok` is refused (`2`) in a flag and in the configuration, with the reason: `kleya does not install grok, because its vendor publishes no digest`. A Node on which somebody else has installed it can use it with a Library as before. No tool has the name of a harness, so `kleya node install` takes both without a flag. An unknown name is refused (`2`), and the message lists the valid ones.
> - **Versions.** A language can have a version, `NAME@VERSION`. Harnesses and all other tools come in the version that this release of Kleya has pinned, and `@` after them is refused (`2`). A name that is given twice is refused, also with two versions.
> - **What a block needs, it brings.** `rust` needs a linker, so `build-tools` is installed too, and a line says so.
> - **No say for the Library.** Its `harnesses` list says for which harnesses it is written, and is a restriction, not a wish. If a server of the Library lacks a command that a tool has, the warning about it ends with `kleya node install dev nodejs`.
>
> `kleya launch --dry-run` prints what would be installed, with versions, for example `installs: claude-code 2.1.358, nodejs 26, uv 0.14.0`. So does `kleya node install --dry-run`, without contacting the Node.
>
> ## What every Node has
>
> The first boot installs what Kleya itself needs, and nobody can deselect it: Git and `jj`, with which `kleya-spaced` works, `nfs-utils` if Spaces are enabled, and the daemons. The system's `python3` belongs to the image, and Kleya uses it. The login shell is that of the image, `bash`.
>
> ## How an installation runs
>
> 1. **One script.** `kleya` renders it from the blocks and sends it with an `Apply` request, as a job. It has the versions, addresses and SHA-256 digests for both architectures, and no secret. The limit is that of any job script, 1 MiB. It runs as the user of `kleya-noded`, `ec2-user` on a launched Node. Only `dnf` and the writing of files in `/etc` use `sudo`.
> 2. **A clean start.** The `env` and `cwd` of the [machine document](../nodes/specs/02-machine-and-jobs.md) apply to every job. They could move an installation to another place, or let mise read and trust the configuration of a repository. So the job names the home directory as its `cwd`. The script then goes to an empty directory of its own, sets its own `PATH`, and keeps only `HOME`, `USER`, `LANG` and the variables for a proxy.
> 3. **Look first.** The script takes a lock in `~/.local/state/kleya`, so that a second installation on the Node ends at once with `another installation is running` (`74`). It removes what an interrupted one left. For each file system, it adds up what is still to be downloaded and unpacked, without the blocks that are there already. For a language or a package, it takes the size of the default version. If less than that and `INSTALL_DISK_RESERVE_BYTES` (1 GiB) is free, it changes nothing and says how much is missing.
> 4. **Blocks side by side.** What several blocks need, such as mise, is installed before them. Then up to `INSTALL_BLOCKS_AT_ONCE` (4) run at the same time, each in a process group of its own. After `INSTALL_BLOCK_SECONDS_MAX` (600) seconds a block is ended with everything that it started, and counts as failed. The packages of all blocks go into one call of `dnf`, because it allows one at a time. If this call fails, `dnf` is called once for each block, so that one bad package does not take the others with it.
> 5. **Checked, then moved into place.** A download goes to a private directory in `/var/tmp`, because `/tmp` is in memory. Its digest is checked before it is unpacked. Then it is moved to its place in one step. A block that fails or is killed leaves no program that is only half there.
> 6. **One line for each block.** It has the name, `installed`, `there already` or `failed`, and the version or the reason. `kleya node install` prints them on stdout, a launch on stderr.
>
>    ```text
>    claude-code	installed	2.1.358
>    nodejs	installed	26.15.1
>    codex	failed	the file from releases.openai.com has another digest than expected
>    ```
>
>    For a block that failed, stderr also has the last `INSTALL_LOG_LINES` (20) lines of what it printed. All of this comes from the Node, so `kleya` escapes it like every [text from other hosts](../design-guidelines.md#text-from-other-hosts).
>
> **A failure.** The other blocks finish. Then the command ends with `74`, and stderr has the command that repeats only what failed: `kleya node install dev codex`. The Node stays ready. No block can end the first boot, because none runs in it.
>
> **A second time.** A harness or tool that is there already stays as it is, whoever installed it. A language that is named with a version is set to that version. Without one, an installed language stays as it is, so `kleya node install dev` never takes a version back. The command can be repeated at any time.
>
> **When it is cut off.** The same command starts it again in each of these cases:
>
> | What happens | What the Node does |
> |---|---|
> | The connection ends, or the caller presses Ctrl-C | `kleya-noded` signals the script, and the script ends its blocks. A call of `dnf` that has begun runs to its end or its time limit, because a package system that is stopped halfway is hard to repair. The lock is held until then |
> | `kleya-noded` or the Node restarts | Everything ends, `dnf` too. The next installation removes the leftovers. If `dnf` was stopped halfway, its block can fail with the message of `dnf`, which says how to repair it |
> | Another program uses `dnf` | `dnf` waits for it, within the 600 seconds |
> | The memory runs out | The kernel ends a process of this installation, and the command exits `77` as for [every job](../nodes/specs/03-process-io-and-terminals.md#control-groups-and-memory) |
>
> ## Where programs go
>
> | What | Place |
> |---|---|
> | Harnesses and single programs | `~/.local/bin`, as a file or a link |
> | Languages from mise | `~/.local/share/mise`, with one shim for each command |
> | Rust | `~/.rustup` and `~/.cargo/bin` |
> | Packages of `dnf` | `/usr/bin` |
>
> All of these are on the [`PATH` of programs](../nodes/specs/03-process-io-and-terminals.md#environment-of-programs) that `kleya-noded` starts. For login shells, `/etc/profile.d/kleya.sh` adds the same directories in the same order. The first boot writes this file. No block changes a start file of the user, so on a host that was enrolled by hand, the login shell finds the programs only if its owner has these directories on the `PATH`.
>
> ## Where blocks work
>
> | Host | Harnesses, `uv`, `gh`, `rex`, `ghostty` | Languages from mise | Blocks with packages: `build-tools`, `dotnet`, `php`, `rust` |
> |---|---|---|---|
> | Node that Kleya launched | Yes | Yes | Yes |
> | Linux on x86_64 or arm64 with glibc 2.34 or later, enrolled by hand | Yes | With `sudo` without a password | With `sudo` without a password and `dnf`, as in Amazon Linux 2023 |
> | macOS and other hosts | No | No | No |
>
> A block that does not work on a host fails before anything is changed, with the reason, such as `php needs dnf, which this host does not have`. On macOS, the operator installs harnesses with the instructions of their vendors.
>
> ## Harnesses
>
> Kleya does not run the installer of a vendor. It downloads the file that the installer would download, checks it and puts it into place.
>
> | Name | Program | Version | Download, unpacked (x86_64) | The vendor's digest | Place |
> |---|---|---|---|---|---|
> | `claude-code` | `claude` | 2.1.358 | 326 MB, the same | In a signed manifest | `~/.local/share/claude/versions/`, link |
> | `codex` | `codex` | 0.180.0 | 200 MB, 500 MB | Published | `~/.codex/packages/standalone/`, link |
> | `opencode` | `opencode` | 2.7.0 | 131 MB, 275 MB | SHA-512, in the npm registry | `~/.local/bin` |
> | `antigravity` | `agy` | 1.6.6 | 134 MB, 360 MB | SHA-512, published | `~/.local/bin` |
> | `kiro` | `kiro-cli` | 3.14.0 | 183 MB, not measured | Published | `~/.local/bin` |
> | `omp` | `omp` | 19.9.0 | 393 MB, the same | Signed, in the release on GitHub | `~/.local/bin` |
>
> - **arm64.** The files are about as large: 351 MB for Claude Code, 201 MB for Codex, 374 MB for OMP.
> - **None needs Node.js.** Servers of a Library that start with `npx` do.
> - **OpenCode** has a second build for x86_64 processors without AVX2. The block looks at `/proc/cpuinfo` and takes the right one.
> - **Kiro** is installed in the build for musl. On arm64, its other build needs glibc 2.39, and Amazon Linux 2023 has 2.34.
> - **First start.** The block of Claude Code sets `hasCompletedOnboarding` in `~/.claude.json` and keeps all other fields, because Claude Code otherwise shows its login screen even if the environment has a token. It does so also if Claude Code is there already. No other block changes a setting.
> - **Updates.** The pinned version is what a Node begins with. Claude Code, Antigravity, Kiro and OMP then update themselves, and Kleya does not turn that off. An operator who wants the version to stay sets the variable of the vendor in the `env` of the [machine document](../nodes/specs/02-machine-and-jobs.md), such as `DISABLE_AUTOUPDATER=1` for Claude Code. Kleya does not update a harness.
> - **Terms.** Each program comes from its vendor under the vendor's terms. Kleya hands on no copy. Who names a harness uses it under these terms.
>
> ## Pinned versions
>
> `pins.txt` in [`kleya-bootstrap-assets`](../../crates/kleya-bootstrap-assets/) has one line for each file: the block, its version, the architecture, the SHA-256 digest, both sizes and the address. For languages and packages, which mise and `dnf` check themselves, it has only the sizes. Whoever adds a line first compares the file with the digest or signature of its vendor, if there is one, and then writes down its SHA-256 digest. A test checks that every block has a line for both architectures, and the CI job compares the sizes. A CI job each week installs every block in a container of Amazon Linux 2023 and reports versions that are newer. A maintainer changes a pin in a pull request, and nothing changes it automatically.
>
> A pin protects against a file that was replaced at its address, and makes two Nodes of one release equal. It does not say that the program is good, and it does not cover what the program downloads later.
>
> ## Limits and exit codes
>
> | Limit | Value | Meaning |
> |---|---|---|
> | `INSTALL_NAMES_MAX` | 32 | Names in one command or list |
> | `INSTALL_VERSION_BYTES_MAX` | 32 | Characters of a version: numbers with dots between them |
> | `INSTALL_BLOCKS_AT_ONCE` | 4 | Blocks that run at the same time |
> | `INSTALL_BLOCK_SECONDS_MAX` | 600 | Time for one block, and for the call of `dnf` |
> | `INSTALL_DISK_RESERVE_BYTES` | 1 GiB | Space that stays free |
> | `INSTALL_LOG_LINES` | 20 | Lines on stderr for a block that failed |
>
> | Situation | Exit |
> |---|---|
> | An unknown name, a version that is not allowed, a name twice, `none` with another name | `2` |
> | A block failed or does not work on this host; too little space; another installation runs | `74` |
> | The Node is not ready | `8` |
> | The memory ran out | `77` |
> | Interrupted | `130` |

### `.specs/nodes/README.md` → table of pages (Add, after the last page)

> | [`specs/08-tools-and-harnesses.md`](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) | Harnesses and tools that `kleya` installs on a Node: choice, blocks, pinned versions, failures |

### `.specs/01-domain-model.md` → Identifiers and names (Add, after `SecretName`)

> | `HarnessId` | One of `antigravity`, `claude-code`, `codex`, `grok`, `kiro`, `omp`, `opencode` | n/a | [model/harness.rs](../../crates/kleya-core/src/model/) |
> | `ToolChoice` | `^[a-z][a-z0-9-]{0,31}(@[0-9]+(\.[0-9]+){0,3})?$`, with a name that is a [tool](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) | 65 | [blocks.rs](../../crates/kleya-core/src/) |

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> Also a Node that does not take the secrets of a program, or no longer has them |

Becomes:

> Also a Node that does not take the secrets of a program, or no longer has them. Also a [harness or tool](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) that could not be installed |

### `.specs/05-bootstrap-rendering.md` → introduction and Responsibilities (Modify)

The introduction and the first responsibility list the assets as [Embedded assets](#specs05-bootstrap-renderingmd--embedded-assets-modify) does below. The second one becomes:

> 2. Compose the first-boot script inside each compute provider plugin (`kleya-node-aws` for AL2023) from `base.sh` and the installation of the daemons. No template engine is involved.

### `.specs/05-bootstrap-rendering.md` → Embedded assets (Modify)

Current text:

> embeds `SETUP_TEMPLATE` (`setup_devbox.sh.j2`), `GHOSTTY_TERMINFO` (`ghostty.terminfo`), `SERVICE_GUARD` (`service.sh`), `SERVICE_INSTALL` (`install_service.sh`), and `RESTART_RULE_INSTALL` (`restart_rule.sh`) via `include_str!`.

Becomes:

> embeds `BASE_SETUP` (`base.sh`), `SERVICE_GUARD` (`service.sh`) and `RESTART_RULE_INSTALL` (`restart_rule.sh`) for the first boot. For [tools and harnesses](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) it embeds `blocks/common.sh`, one file in `blocks/` for each block, `blocks/pins.txt` and `ghostty.terminfo`. All of it is embedded via `include_str!`.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

The whole paragraph that begins with "The embedded template installs zsh". Current text, in its first sentence:

> jj, Python, uv, Claude Code, Codex, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> The first boot installs Git and `jj`, and writes `/etc/profile.d/kleya.sh`, which puts the [directories of tools](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) on the `PATH` of login shells. Then it installs the daemons as described above. It installs no harness and no language: `kleya` does that [once the Node is ready](#specsnodesspecs08-tools-and-harnessesmd-add-new-page). It does not run `dnf update`, because Amazon Linux 2023 ties its package lists to the version of the image, and Kleya launches the newest image.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> `jj` is installed in the version that the tests of Kleya use, `JJ_CLI_VERSION` of `kleya-bootstrap-assets`.

Becomes:

> `jj` is installed from the archive of its GitHub release, with a pinned SHA-256 digest for each architecture, in the version that the tests of Kleya use, `JJ_CLI_VERSION` of `kleya-bootstrap-assets`.

### `.specs/05-bootstrap-rendering.md` → Node.js (Remove)

Current text begins:

> The template installs [mise](https://mise.jdx.dev) into `~/.local/bin/mise`, and with it the newest Node.js of the major version `node_major` that is at least a day old, which is a rule of mise.

The section up to "Restart rule" goes. [Languages and terminal tools for Nodes](2026-12-30-node_tools.md#proposed-changes) has what takes its place. The decisions *Source of Node.js*, *Version of mise*, *Untrusted configuration* and *Node.js without a binary* move there too, and *A missing Node.js does not end the bootstrap* goes. In the assumptions, `github.com` stays reachable for `jj`, and `tic` and the rest about Node.js go.

### `.specs/02-cli-surface.md` → Subcommands (Modify)

Current text:

>              [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

Becomes:

>              [--harness NAME]... [--tool NAME[@VERSION]]...
>              [--remote-job FILE] [--space SPACE [--ws WS] [--shared-write]

### `.specs/02-cli-surface.md` → Subcommands (Add, before the line of `kleya node revoke`)

> ```text
> kleya node install HANDLE [NAME[@VERSION]]... [--dry-run]
> ```

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Add, after `kleya node provider`)

> - `kleya node install HANDLE [NAME[@VERSION]]...` installs [harnesses and tools](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) on a paired Node. Without a name it installs those of `default_harnesses` and `default_tools`. `kleya launch` does the same with `--harness` and `--tool`. `kleya node harness` only starts a program and installs nothing.

### `.specs/03-configuration.md` → Canonical schema (Modify)

Current text:

> default_library = "team"

Becomes:

> default_library = "team"
>
> # What `kleya launch` installs unless `--harness` or `--tool` is given. [] installs none.
> default_harnesses = ["claude-code"]
> default_tools = ["nodejs", "uv"]

### `.specs/03-configuration.md` → Canonical schema (Remove)

Current text:

> install_ghostty_terminfo = true

### `.specs/03-configuration.md` → Canonical schema (Modify)

Current text:

> on `default_provider`, `default_library`, `capabilities`, `spaces`, `credentials`, and `providers`

Becomes:

> on `default_provider`, `default_library`, `default_harnesses`, `default_tools`, `capabilities`, `spaces`, `credentials`, and `providers`

### `.specs/03-configuration.md` → Built-in defaults (Add, after `default_library`)

> | `default_harnesses` | `["claude-code"]` | [Harnesses](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) for `kleya launch` and for `kleya node install` without names |
> | `default_tools` | `["nodejs", "uv"]` | The same for tools, each with a version if wanted, such as `"java@21"` |

### `.specs/03-configuration.md` → Validation (Add, after `default_library`)

> - `default_harnesses` and `default_tools` follow the rules of `--harness` and `--tool`, except that an empty list takes the place of `none`.

### `.specs/06-launch-and-connect.md` → Responsibilities (Modify)

Current text:

> attaches any requested Space, applies `RemoteMachine`, attaches the Library, runs `RemoteJob`

Becomes:

> attaches any requested Space, applies `RemoteMachine`, installs harnesses and tools, attaches the Library, runs `RemoteJob`

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Modify)

Current text:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, attach the

Becomes:

> then attach any requested Space via `kleyad`, apply `RemoteMachine`, install [harnesses and tools](#specs06-launch-and-connectmd--harnesses-and-tools-of-a-launch-add-before-library-of-a-launch), attach the

### `.specs/06-launch-and-connect.md` → Progress of a launch (Modify)

Current text:

> `attaching space '<space>'`, `applying machine settings`, `attaching the Library '<name>'` or `running the job` says so.

Becomes:

> `attaching space '<space>'`, `applying machine settings`, `installing <names>`, `attaching the Library '<name>'` or `running the job` says so.

### `.specs/06-launch-and-connect.md` → Library of a launch (Modify)

The example under "Any other end" gets the line `kleya node install dev claude-code nodejs uv` between those of `kleya node configure` and `kleya library attach`.

### `.specs/06-launch-and-connect.md` → Harnesses and tools of a launch (Add, before "Library of a launch")

> ## Harnesses and tools of a launch
>
> The [lists](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) are checked before `kleya` contacts the provider, so a wrong name launches nothing. The installation begins after `ready:` is printed. Its time does not count towards the 900 seconds of readiness, and stderr says `installing claude-code, nodejs, uv` and then has one line for each block.
>
> - **A failure** stops the launch like at any stage, with `74`, because a job or shell that follows may need what is missing. The Node keeps running, and stderr has the commands that go on, first `kleya node install` with the names that failed.
> - **Any other end.** If a launch has started a Node and ends before the installation, because an earlier stage failed or it was interrupted, stderr names `kleya node install` with all names and then every later step that is not done. It does so with and without a Library, because almost every launch installs something.
> - **Launches that do not wait** install nothing. `--no-wait-bootstrap` and `--enrollment fingerprint` refuse `--harness` and `--tool` (`2`), except with `none`. If the provider settles on `fingerprint` by itself, they are refused then, before anything is started, as `--preset` is. The defaults do not stop such a launch. stderr then has `once the Node is paired and ready, run: kleya node install dev claude-code nodejs uv`.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Modify)

Current text:

> `kleya node configure\|apply\|exec\|harness\|terminal\|copy\|enroll\|update`

Becomes:

> `kleya node configure\|apply\|install\|exec\|harness\|terminal\|copy\|enroll\|update`

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> Applies `RemoteMachine`, attaches the [Library]

Becomes:

> Applies `RemoteMachine`, installs [harnesses and tools](#specsnodesspecs08-tools-and-harnessesmd-add-new-page), attaches the [Library]

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Environment of programs (Add, at the end)

> **`TERM`.** A program with a PTY gets the `TERM` of the operator's terminal. If the Node has no definition for it in `~/.terminfo`, `/etc/terminfo`, `/lib/terminfo` or `/usr/share/terminfo`, it gets `xterm-256color` instead, and `kleya-noded` logs each such name once. Programs would otherwise fail with `unknown terminal type`, or draw wrongly. This concerns `xterm-ghostty` and `xterm-rex`, which Amazon Linux 2023 does not have. The tool [`ghostty`](2026-12-30-node_tools.md#proposed-changes) adds the first one.
>
> **A harness or tool that is missing.** If the program that was not found belongs to a [block](#specsnodesspecs08-tools-and-harnessesmd-add-new-page), `kleya` adds a line: `install it with: kleya node install dev codex`. If an installation is still running, the line is the same, and that command then says so.

### `.specs/nodes/specs/05-compute-provider-plugins.md` → Reference AWS provider (`kleya-node-aws`) (Modify)

Current text:

> `ami_id` (an image in place of the alias), `install_ghostty_terminfo` (`true`), and `account_id`

Becomes:

> `ami_id` (an image in place of the alias), and `account_id`

### `.specs/08-testing.md` → Snapshot tests (`insta`) (Modify)

Current text:

> cover AL2023 Node bootstrap across Ghostty, enrollment mode, and capability combinations. Review changes with `cargo insta review`; never regenerate blindly. The largest script, with every option and both architectures, must leave at least 4 KiB of the 16 KiB limit.

Becomes:

> cover AL2023 Node bootstrap across enrollment mode and capability combinations. Those in `crates/kleya-core/` cover each [block](#specsnodesspecs08-tools-and-harnessesmd-add-new-page), the default choice and all blocks together. Review changes with `cargo insta review`; never regenerate blindly. The largest first-boot script, with both architectures, must leave at least 8 KiB of the 16 KiB limit.

### `.specs/08-testing.md` → CI matrix (Add, after `floci`)

> | `blocks` | Each week, by hand, and for a pull request that changes `crates/kleya-bootstrap-assets/assets/blocks/`: install every block alone, and the default choice twice, in a container `amazonlinux:2023` on x86_64 and arm64. Each program is started once with its version command. Report newer versions | **No** (`continue-on-error: true`) |

---

## Type changes

In [`canonical-types.schema.json`](../canonical-types.schema.json), `BootstrapVars` goes, and `Config` gets two fields. `HarnessId` moves there from [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json), which keeps the name as a `$ref`:

```json
{
  "$defs": {
    "HarnessId": {
      "type": "string",
      "enum": ["antigravity", "claude-code", "codex", "grok", "kiro", "omp", "opencode"]
    },
    "ToolChoice": {
      "type": "string",
      "description": "Name of a tool, for a language with an optional version. The names are those of the page on tools.",
      "pattern": "^[a-z][a-z0-9-]{0,31}(@[0-9]+(\\.[0-9]+){0,3})?$",
      "maxLength": 65
    },
    "Config": {
      "$comment": "Adds two fields.",
      "properties": {
        "default_harnesses": {
          "type": "array",
          "items": {"$ref": "#/$defs/HarnessId"},
          "uniqueItems": true,
          "maxItems": 32,
          "default": ["claude-code"]
        },
        "default_tools": {
          "type": "array",
          "items": {"$ref": "#/$defs/ToolChoice"},
          "uniqueItems": true,
          "maxItems": 32,
          "default": ["nodejs", "uv"]
        }
      }
    }
  }
}
```

`NodeLaunchSpec`, `node-provider/v1`, `kleya/node/1` and the exit codes stay as they are. The settings `install_ghostty_terminfo`, `install_dev_tools`, `node_major` and `python_version` leave `[providers.aws]`. A file that still has one is refused (`2`), as for any unknown field. The message names the setting, and the release notes say what to write in its place, for example `default_tools = ["nodejs@22", "uv"]` for `node_major = 22`.

---

## Implementation notes

### Why over the connection and not in user data

| | In the user data (as today) | Over the connection (proposed) |
|---|---|---|
| Limit | 16 KiB compressed. The largest script has about 6.8 KiB today, 4 KiB of it for tools | 1 MiB. The first boot goes down to about 3 KiB |
| Nodes that run, or were not launched by Kleya | Need a second way | The same way |
| Failure | Must be written to a file, found and reported. Before the Node is ready it cannot be repaired | Is printed where the operator waits, and the same command repairs it |
| New providers | Each has to pass the choice on | Nothing to do |
| Launch that does not wait | Works | Installs nothing |
| Caller goes away | Goes on | Ends, and is started again |
| Connection to the Node | Not needed | Needed for the whole installation |

The sizes are from compressing the template and the snapshots of `main` with gzip at level 9. The last three rows are the price. A launch that does not wait already leaves out the Library, the machine document and the job for the same reason.

### Entry points

- [`setup_devbox.sh.j2`](../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) becomes `base.sh`. [`bootstrap.rs`](../../crates/kleya-node-aws/src/bootstrap.rs) puts it together with the installation of the daemons.
- `HarnessId` moves from [`names.rs`](../../crates/node-core/src/library/names.rs) of `node-core` to `model/` of `kleya-core`, because the configuration and the blocks need it, and `node-core` depends on `kleya-core`. `node-core` exports it again. It gets the program name of each harness, which today is a second list in [`program.rs`](../../crates/kleya-cli/src/library/run/program.rs) of `kleya library run`.
- A new module `blocks` in `kleya-core`, beside [`bootstrap/`](../../crates/kleya-core/src/bootstrap/), has the table of blocks, parses names, adds what a block needs and renders the script. It is pure, so a snapshot or a container can use its output directly.
- [`launch_rest.rs`](../../crates/kleya-cli/src/launch_rest.rs) gets `Step::Install` between `Machine` and `Library`, and so its commands to go on. Today only a launch with a Library or with secrets prints the commands for steps that it did not reach. Now each launch does. `node.rs` checks the flags before and after the provider has settled the enrollment.
- [`session.rs`](../../crates/node-daemon/src/session.rs) of `node-daemon` gets the look for `TERM`. A definition lies in a directory named by the first letter of the name, or by its two hexadecimal digits on macOS.
- **How the script ends its children.** `kleya-noded` signals only the process group of the script, and each block has one of its own. So the script catches `SIGTERM` and ends the groups of its blocks within the 5 seconds before `SIGKILL`. It cannot signal `dnf`, which runs as `root`. The time limit of `dnf` is therefore inside of `sudo`: `sudo timeout -k 10 600 dnf …`. The process that waits for it has left the group, holds the lock, and stays in the control group of the session.
- The test `nodes_and_ci_install_the_same_jj` in `kleya-bootstrap-assets` looks for the version of `jj` in the template, and then looks in `base.sh`.
- The limits go into `limits.rs` of `kleya-core`.

### What a launch no longer does

Left out are `dnf update`, five packages with their dependencies, Oh My Zsh with two plugins, the whole Rust toolchain, GitHub CLI, Python 3.12 and Codex (200 MB). How many seconds that saves was not measured, because nobody has recorded the times of a first boot. Pull request 1 records them on one Node, and pull request 4 compares.

### Sources for the harnesses

Read on 2026-12-30. The installer scripts were read as files, and nothing was run. The addresses, versions and published digests in the table of harnesses exist for both architectures. For Codex, Kiro and Antigravity (arm64) the downloaded file had the digest that the vendor publishes. The terms of use of Google and Kiro were not read. Grok Build is left out: its [installer](https://x.ai/cli/install.sh) names versioned files, but no digest.

| Harness | Where it comes from | Not verified |
|---|---|---|
| Claude Code | [Setup](https://code.claude.com/docs/en/setup): file, signed manifest and directory layout are documented | Amazon Linux 2023 is not in the vendor's list of systems. It works there today. `hasCompletedOnboarding` is not documented |
| Codex | [Installer](https://chatgpt.com/codex/install.sh), archive and `SHA256SUMS` on `releases.openai.com`. Apache-2.0 | Asks whether to trust a directory in its first interactive start |
| OpenCode | npm packages `@opencode/cli-linux-x64` and `-arm64` with the program in it. MIT | |
| Antigravity | [Installer](https://antigravity.google/cli/install.sh), manifests with SHA-512 | First interactive start asks for a role and for terms. No setting found that answers it |
| Kiro | [Installation](https://kiro.dev/docs/cli/installation/), manifest with SHA-256 | The build for musl on Amazon Linux. The unpacked size: the installer asks for up to 1.81 GiB while archive and files are both there |
| OMP | [Releases on GitHub](https://github.com/can1357/oh-my-pi/releases). MIT | Several releases each week, so the pin is old soon |

### Pull requests

Each leaves a state that can be released. What the fourth one takes out of the first boot can by then be had by name, except zsh, Oh My Zsh, tmux and `rsync`. As long as a harness or tool has no block yet, its name is refused like an unknown one.

1. **Repairs of the first boot.** `jj` comes from its archive, with digests. A failure of Claude Code ends no bootstrap any more. `kleya-noded` replaces an unknown `TERM`. Code without a caller goes: `session.py` with `enable_credential_forwarding`, `install_service.sh`, `extra_pre_lines`, `extra_post_lines` and `encode_user_data_passthrough`. The times of a first boot are recorded.
2. **Blocks and `kleya node install`**, with `claude-code`, `codex`, `nodejs` and `uv`, for Nodes that run. A launch installs what it does today, with Node.js 26 in place of 24, and its template writes the same files of mise as the block.
3. **Blocks for the rest of today's first boot**: `python`, `rust`, `gh`, `build-tools` and `ghostty`, from the [second document](2026-12-30-node_tools.md#implementation-notes).
4. **The switch.** `--harness`, `--tool`, the two defaults, and the small first boot. zsh, Oh My Zsh, tmux, `rsync`, `dnf update` and the four settings go. The release notes say which name brings back what: for example `--harness codex --tool gh --tool rust`.
5. **The other four harnesses**, `antigravity`, `kiro`, `omp` and `opencode`, and the CI job. It needs only 2, so it can come before 3 or 4.
6. **More languages, and Rex**: `go`, `java`, `dotnet`, `ruby`, `php` and `rex`. It needs only 2 too.

The parts of the spec pages that describe a later pull request are merged with that one. [Logins](2026-12-30-harness_logins.md) are independent of all of these, except for the lines that a launch prints about them.

### Tests

- Choice: `grok` in the flag, in the configuration and for `kleya node install`; nothing, one flag, both flags, `none`, `none` with another name, a name twice, a harness given to `--tool` and the reverse, an empty list, a configured version. 31, 32 and 33 names; a version of 32 and 33 characters, `@`, `@latest`, `@1;id`.
- The rendered script passes `bash -n`, has no address without a digest, and is below 1 MiB with all blocks.
- The script itself, with a local web server and a home directory of its own: a wrong digest, a file cut short, a server that stops sending, a block over its time, a full disk, two installations at once, a kill in the middle and then a second run, `dnf` that fails for one package. `SIGTERM` to the script while a block and a stand-in for `dnf` run: the block ends, the stand-in ends by itself, and until then a second run says that another installation runs.
- An environment with `CI=1`, `MISE_DATA_DIR`, `CARGO_HOME`, `XDG_DATA_HOME` and another `PATH`, and a working directory with a `mise.toml` that has `[env]`: the result is the same as without.
- Output of a block with control characters is escaped.
- Launch: a wrong name launches nothing; a failing block stops before the Library and names the commands; `--no-wait-bootstrap` with the flags, with `none` and with the defaults; `--connect` after a failure; an interruption before the installation, without a Library, names the command; a provider that settles on `fingerprint` by itself.
- `TERM`: known in each of the four directories, unknown, empty, with `/` in it.
- An old configuration file with each of the four settings.
- One ignored test in `kleya-core` renders a choice and runs it in a local container. The CI job uses it, and so does whoever works on a block: it takes the names from the environment, so one block can be tried alone.
- By hand on a Node of each architecture, and on the smallest instance that Kleya can launch: the default, all harnesses together, and each harness started once.

---

## Merge plan

1. Apply each block to its page, together with those of [the second document](2026-12-30-node_tools.md#merge-plan), which has the text that replaces the section on Node.js. The links to the new page then lead to `nodes/specs/08-tools-and-harnesses.md`, and those inside of it are adjusted to its place. Fold in both schemas, and adjust the documents outside of `.specs/` that are listed above.
2. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

What this means for other proposed changes:

- **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** changes the same list of tools and decides "Settings for harnesses: None". Its block for `05-bootstrap-rendering.md` is on `main` already. This change replaces both.
- **[Shared cache of compiled results](2026-12-26-spaces_cache.md)** adds `sccache` to the template. It becomes a block, which `rust` brings.
- **[More AWS compute backends](2026-12-26-aws_compute_backends.md)** installs the "development environment" in a container. It installs only the base. A MicroVM image can run the same rendered script while it is built, so that its Nodes find the harnesses `there already`.
- **[Prepare an AWS account](2026-12-26-aws_resource_setup.md)** and **[More AWS compute backends](2026-12-26-aws_compute_backends.md)** quote `install_ghostty_terminfo` in their blocks. The setting is left out there.
- **[Attach a Library](merged/2026-12-26-node_library.md)** says that Kleya installs no harness and no runtime. The Library still does not. Its non-goal gets "as part of a Library".
- **[Let agents go on without the caller](2026-12-26-node_agent_jobs.md)** adds the unit `kleya-taskd@.service` to the first boot. It belongs to the base, and nothing changes for it. The Library has page `06`, that change `07`, and this one `08`.
- **[Say what a launch waits for](2026-12-26-launch_progress.md)** and [Recognise the end of the first boot](2026-12-26-first_boot_readiness.md) stay as they are: the first boot only gets shorter.

---

## Assumptions and open questions

**Assumptions**

- The hosts of the vendors, `github.com`, `registry.npmjs.org` and `nodejs.org` can be reached from the Node.
- Vendors keep old versions at their addresses. If one does not, the block fails with the HTTP status until a new release of Kleya has a new pin.
- `kleya` is used before its first stable release, so no old configuration is translated.
- Four downloads at once fit into the memory of the smallest instances, because they go to the disk. Whether `dnf` and Claude Code, for which its vendor asks for 4 GB, are of use on 512 MiB was not tried.

**Decisions**

- *Default harness.* **Claude Code alone.** The owner decided this. Codex is no longer installed unless it is named or in `default_harnesses`.
- *Naming a harness.* **Exactly the named ones, and several are possible.** The owner decided this. Claude Code is installed beside another harness only if it is named too.
- *First boot.* **Blocks that are chosen, and no terminal comfort.** The owner decided this: zsh, Oh My Zsh and tmux go, and languages and tools are options.
- *One mechanism.* **Blocks for tools and harnesses, new Nodes and running ones.** The owner asked for a composable `bash` script, and it is one.
- *Two flags.* **`--harness` and `--tool`.** With one flag, `--tool go` would have to remove Claude Code, or `--harness codex` would have to keep it.
- *Flag and configuration.* **The flag replaces the list.** Adding to it would need a way to take something away.
- *No vendor's installer.* **Kleya downloads the file itself.** The installers change without notice, edit start files of the shell, and most of them fetch the newest version.
- *A failed block stops the launch.* **One rule for named and for default blocks.** A job that starts `codex` without Codex would fail later and less clearly.
- *No list of installed blocks in `kleya status`.* **The programs are the truth.** A list would be wrong as soon as a harness updates itself or somebody deletes a file.
- *Where the blocks run.* **Over the connection, not in the first-boot script.** The owner agreed. The gain is one way for new and running Nodes, and a failure that can be repaired. The price is that a launch which does not wait installs nothing, and that the caller stays connected until the end. The [table above](#why-over-the-connection-and-not-in-user-data) has the reasons.
- *Launches that do not wait.* **They install nothing.** Anything else needs a second mechanism in the user data.
- *Default tools.* **`nodejs` and `uv`.** Servers of a Library mostly start with `npx` or `uvx`, and everything else is one name away. GitHub CLI, Rust and Python are no longer on every Node. Who opens pull requests from Nodes writes `default_tools = ["nodejs", "uv", "gh"]` once.
- *Grok Build.* **Kleya does not install it.** The owner decided this. Its vendor publishes no digest, and one of our own would only show that the file is the one that we saw. `HarnessId` keeps the name for the Library and for logins, so a Grok Build that somebody has installed works.
- *Updates of harnesses.* **They may update themselves, as today.** The pin holds for the first start. Vendors turn off old versions, and Nodes live for a short time.
- *macOS.* **Not in this change.** A Mac is somebody's computer, where the harness mostly exists already.
- *`rsync` and `tmux`.* **They leave the first boot and get no block.** `kleya node copy` copies files, a session of `rex` survives a connection, and a job can install any package with `sudo dnf install`.

**Open questions**

- *May Claude Code be the default under Anthropic's terms?* The [page on legal questions](https://code.claude.com/docs/en/legal-and-compliance) says that "preinstalling or running Claude Code in your products or services (e.g. in hosted sandboxes or other agent infrastructure) requires agreeing to our Commercial Terms of Service", and names conditions, such as that the program is not modified. It does not say whether a tool counts that downloads Claude Code to a machine of the operator. Kleya does this already today, hosts nothing and does not modify the program. *For now:* the default stays. The owner asks Anthropic before the first stable release, together with the question in the [third document](2026-12-30-harness_logins.md#assumptions-and-open-questions).
