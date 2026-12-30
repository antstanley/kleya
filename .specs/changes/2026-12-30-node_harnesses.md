# Change: Choose the harnesses and tools of a Node

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** nodes, cli, configuration, bootstrap, `kleya`, `kleya-noded`, `kleya-node-aws`

`kleya launch --harness NAME --tool NAME` will say what a new Node gets, and `kleya node install HANDLE NAME...` will add the same to a Node that already runs. All seven harnesses that a Library supports can be chosen. If nobody says anything, a Node gets Claude Code, Node.js and `uv`. The first-boot script shrinks to what a Node needs to connect. Everything else becomes a small **block** that `kleya` runs over its own connection once the Node is ready. zsh, Oh My Zsh and tmux go.

This is the first of three documents. [Languages and terminal tools for Nodes](2026-12-30-node_tools.md) lists the blocks that are not harnesses. [One login for each harness](2026-12-30-harness_logins.md) says how a harness gets its login. This one can be built and released without the third.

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
| [`02-cli-surface.md`](../02-cli-surface.md) | `--harness`, `--tool`, `kleya node install` |
| [`03-configuration.md`](../03-configuration.md) | `default_harnesses`, `default_tools`. `install_ghostty_terminfo` goes |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | New step of a launch |
| [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya node install` in the table of commands |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | The step in the list of a launch |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | An unknown `TERM`; what to do if a harness is missing |
| [`nodes/specs/05-compute-provider-plugins.md`](../nodes/specs/05-compute-provider-plugins.md) | Settings that go |
| [`08-testing.md`](../08-testing.md) | Tests of the blocks |

User documentation in the same delivery: [`docs/nodes.md`](../../docs/nodes.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/getting-started.md`](../../docs/getting-started.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md) (one command uses `zsh`) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md). [`00-overview.md`](../00-overview.md) and [`README.md`](../README.md) name the terminal definition of Ghostty in one line each, which is adjusted.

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
> - **Names.** Harnesses have the names of a Library: `antigravity`, `claude-code`, `codex`, `grok`, `kiro`, `omp` and `opencode`. No tool has the name of a harness, so `kleya node install` takes both without a flag. An unknown name is refused (`2`), and the message lists the valid ones.
> - **Versions.** A language can have a version, `NAME@VERSION`. Harnesses and all other tools come in the version that this release of Kleya has pinned, and `@` after them is refused (`2`). A name that is given twice is refused, also with two versions.
> - **What a block needs, it brings.** `rust` needs a linker, so `build-tools` is installed too, and a line says so.
> - **No say for the Library.** Its `harnesses` list says for which harnesses it is written, and is a restriction, not a wish. If a server of the Library lacks a command that a tool has, the warning about it ends with `kleya node install dev nodejs`.
>
> `kleya launch --dry-run` prints what would be installed, with versions, for example `installs: claude-code 2.1.358, nodejs 24, uv 0.14.0`. So does `kleya node install --dry-run`, without contacting the Node.
>
> ## What every Node has
>
> The first boot installs what Kleya itself needs, and nobody can deselect it: Git and `jj`, with which `kleya-spaced` works, `nfs-utils` if Spaces are enabled, and the daemons. The system's `python3` belongs to the image, and Kleya uses it. The login shell is that of the image, `bash`.
>
> ## How an installation runs
>
> 1. **One script.** `kleya` renders it from the blocks and sends it with an `Apply` request. It has the versions, addresses and SHA-256 digests for both architectures, and no secret. The limit is that of any job script, 1 MiB.
> 2. **Look first.** The script takes a lock, so that a second installation on the Node ends at once with `another installation is running` (`74`). It removes what an interrupted one left. It adds up the unpacked size of all blocks. If less than that and `INSTALL_DISK_RESERVE_BYTES` (1 GiB) is free, it changes nothing and says how much is missing.
> 3. **Blocks side by side.** Up to `INSTALL_BLOCKS_AT_ONCE` (4) run at the same time, each in a process of its own with at most `INSTALL_BLOCK_SECONDS_MAX` (600) seconds. The packages of all blocks go into one call of `dnf`, because it allows one at a time. If this call fails, `dnf` is called once for each block, so that one bad package does not take the others with it.
> 4. **Checked, then moved into place.** A download goes to a directory in `/var/tmp`, because `/tmp` is in memory. Its digest is checked before it is unpacked. Then it is moved to its place in one step. A block that fails or is killed leaves nothing behind.
> 5. **One line for each block.** It has the name, `installed`, `there already` or `failed`, and the version or the reason. `kleya node install` prints them on stdout, a launch on stderr.
>
>    ```text
>    claude-code	installed	2.1.358
>    nodejs	installed	24.24.0
>    codex	failed	the file from releases.openai.com has another digest than expected
>    ```
>
> **A failure.** The other blocks finish. Then the command ends with `74`, and stderr has the command that repeats only what failed: `kleya node install dev codex`. The Node stays ready. No block can end the first boot, because none runs in it.
>
> **A second time.** A harness or tool that is there already stays as it is, whoever installed it. A language is set to the version that is named. So the command can be repeated at any time.
>
> **If the connection ends**, the installation ends with it, like every program without a caller. The same command starts it again.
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
> | Host | Harnesses, `uv`, `gh`, `rex`, `ghostty` | Languages from mise | Blocks with packages |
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
> | Name | Program | Version | Download, unpacked (x86_64) | Digest | Place |
> |---|---|---|---|---|---|
> | `claude-code` | `claude` | 2.1.358 | 326 MB, the same | From the vendor, signed | `~/.local/share/claude/versions/`, link |
> | `codex` | `codex` | 0.180.0 | 200 MB, 500 MB | From the vendor | `~/.codex/packages/standalone/`, link |
> | `opencode` | `opencode` | 2.7.0 | 131 MB, 275 MB | From the npm registry | `~/.local/bin` |
> | `grok` | `grok` | 1.0.122 | 93 MB, 240 MB | Our own, the vendor has none | `~/.local/bin` |
> | `antigravity` | `agy` | 1.6.6 | 134 MB, 360 MB | From the vendor | `~/.local/bin` |
> | `kiro` | `kiro-cli` | 3.14.0 | 180 MB, 242 MB | From the vendor | `~/.local/bin` |
> | `omp` | `omp` | 19.9.0 | 393 MB, the same | From the release on GitHub | `~/.local/bin` |
>
> - **None needs Node.js.** Servers of a Library that start with `npx` do.
> - **OpenCode** has a second build for x86_64 processors without AVX2. The block looks at `/proc/cpuinfo` and takes the right one.
> - **Kiro** is installed in the build for musl, because that depends on no version of glibc.
> - **First start.** The block of Claude Code sets `hasCompletedOnboarding` in `~/.claude.json` and keeps all other fields, because Claude Code otherwise shows its login screen even if the environment has a token. No other block changes a setting.
> - **Updates.** The pinned version is what a Node begins with. Claude Code, Antigravity, Kiro and OMP then update themselves, and Kleya does not turn that off. An operator who wants the version to stay sets the variable of the vendor in the `env` of the [machine document](../nodes/specs/02-machine-and-jobs.md), such as `DISABLE_AUTOUPDATER=1` for Claude Code. Kleya does not update a harness.
> - **Terms.** Each program comes from its vendor under the vendor's terms. Kleya hands on no copy. Who names a harness uses it under these terms.
>
> ## Pinned versions
>
> `pins.txt` in [`kleya-bootstrap-assets`](../../crates/kleya-bootstrap-assets/) has one line for each file: the block, its version, the architecture, the SHA-256 digest, both sizes and the address. A test checks that every block has a line for both architectures. A CI job each week installs every block in a container of Amazon Linux 2023 and reports versions that are newer. A maintainer changes a pin in a pull request, and nothing changes it automatically.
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
>
> | Situation | Exit |
> |---|---|
> | An unknown name, a version that is not allowed, a name twice, `none` with another name | `2` |
> | A block failed or does not work on this host; too little space; another installation runs | `74` |
> | The Node is not ready | `8` |
> | Interrupted | `130` |

### `.specs/nodes/README.md` → table of pages (Add, after the last page)

> | [`specs/08-tools-and-harnesses.md`](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) | Harnesses and tools that `kleya` installs on a Node: choice, blocks, pinned versions, failures |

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

The section up to "Restart rule" goes. [Languages and terminal tools for Nodes](2026-12-30-node_tools.md#proposed-changes) has what takes its place. The decisions *Source of Node.js*, *Version of mise*, *Untrusted configuration* and *Node.js without a binary* move there too, and *A missing Node.js does not end the bootstrap* goes. In the assumptions, `github.com` stays reachable for `jj`, and the rest about Node.js goes.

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

### `.specs/06-launch-and-connect.md` → Harnesses and tools of a launch (Add, before "Library of a launch")

> ## Harnesses and tools of a launch
>
> The [lists](#specsnodesspecs08-tools-and-harnessesmd-add-new-page) are checked before `kleya` contacts the provider, so a wrong name launches nothing. The installation begins after `ready:` is printed. Its time does not count towards the 900 seconds of readiness, and stderr says `installing claude-code, nodejs, uv` and then has one line for each block.
>
> - **A failure** stops the launch like at any stage, with `74`, because a job or shell that follows may need what is missing. The Node keeps running, and stderr has the commands that go on, first `kleya node install` with the names that failed.
> - **Launches that do not wait** install nothing. `--no-wait-bootstrap` and `--enrollment fingerprint` refuse `--harness` and `--tool` (`2`), except with `none`. The defaults do not stop such a launch. stderr then has `once the Node is paired and ready, run: kleya node install dev claude-code nodejs uv`.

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

In [`canonical-types.schema.json`](../canonical-types.schema.json), `BootstrapVars` goes, and `Config` gets two fields:

```json
{
  "$defs": {
    "HarnessName": {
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
          "items": {"$ref": "#/$defs/HarnessName"},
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

The sizes are from compressing the template and the snapshots of `main` with gzip at level 9. The last two rows are the price. A launch that does not wait already leaves out the Library, the machine document and the job for the same reason.

### Entry points

- [`setup_devbox.sh.j2`](../../crates/kleya-bootstrap-assets/assets/setup_devbox.sh.j2) becomes `base.sh`. [`bootstrap.rs`](../../crates/kleya-node-aws/src/bootstrap.rs) puts it together with the installation of the daemons.
- A new module `blocks` in `kleya-core`, beside [`bootstrap/`](../../crates/kleya-core/src/bootstrap/), has the table of blocks, parses names, adds what a block needs and renders the script. It is pure, so a snapshot or a container can use its output directly.
- [`launch_rest.rs`](../../crates/kleya-cli/src/launch_rest.rs) gets `Step::Install` between `Machine` and `Library`, and so its commands to go on.
- [`session.rs`](../../crates/node-daemon/src/session.rs) of `node-daemon` gets the look for `TERM`. A definition lies in a directory named by the first letter of the name, or by its two hexadecimal digits on macOS.
- `HarnessId` in [`names.rs`](../../crates/node-core/src/library/names.rs) gets the program name of each harness.
- The limits go into `limits.rs` of `kleya-core`.

### What a launch no longer does

Left out are `dnf update`, five packages with their dependencies, Oh My Zsh with two plugins, the whole Rust toolchain, GitHub CLI, Python 3.12 and Codex (200 MB). How many seconds that saves was not measured, because nobody has recorded the times of a first boot. Pull request 1 records them before and after on one Node.

### Sources for the harnesses

Read on 2026-12-30. The installer scripts were read as files, and nothing was run. For Codex, Kiro and Antigravity (arm64) the downloaded file had the digest that the vendor publishes.

| Harness | Where it comes from | Not verified |
|---|---|---|
| Claude Code | [Setup](https://code.claude.com/docs/en/setup): file, signed manifest and directory layout are documented | Amazon Linux 2023 is not in the vendor's list of systems. It works there today. `hasCompletedOnboarding` is not documented |
| Codex | [Installer](https://chatgpt.com/codex/install.sh), archive and `SHA256SUMS` on `releases.openai.com`. Apache-2.0 | Asks whether to trust a directory in its first interactive start |
| OpenCode | npm packages `@opencode/cli-linux-x64` and `-arm64` with the program in it. MIT | |
| Grok Build | [Installer](https://x.ai/cli/install.sh) names versioned files | No digest and no switch for updates found. Whether it updates itself in this place |
| Antigravity | [Installer](https://antigravity.google/cli/install.sh), manifests with SHA-512 | First interactive start asks for a role and for terms. No setting found that answers it |
| Kiro | [Installation](https://kiro.dev/docs/cli/installation/), manifest with SHA-256 | The build for musl on Amazon Linux |
| OMP | [Releases on GitHub](https://github.com/can1357/oh-my-pi/releases). MIT | Several releases each week, so the pin is old soon |

### Pull requests

1. **A small first boot.** zsh, Oh My Zsh, tmux, `chsh`, `rsync`, `dnf update`, Rust, GitHub CLI, Python 3.12, Development Tools, Codex and the Ghostty definition leave the template. `jj` comes from its archive. `kleya-noded` replaces an unknown `TERM`. The four settings go. Node.js, `uv` and Claude Code stay in the template for now, and a failure of Claude Code ends no bootstrap any more. This alone gives the smaller and faster default.
2. **Dead code.** `session.py` with `enable_credential_forwarding`, `install_service.sh`, `extra_pre_lines`, `extra_post_lines` and `encode_user_data_passthrough` have no caller outside of tests.
3. **Blocks.** The module, `kleya node install`, `--harness`, `--tool` and the two defaults, with the blocks `claude-code`, `codex`, `nodejs` and `uv`. The template keeps only the base.
4. **The other five harnesses**, and the CI job.
5. **Languages and terminal tools**, in the order of [their document](2026-12-30-node_tools.md#implementation-notes).

Between 1 and 3, a Node has no Codex, Rust or GitHub CLI unless a job installs them, so no release should be made in between. [Logins](2026-12-30-harness_logins.md) are independent of all of these.

### Tests

- Choice: nothing, one flag, both flags, `none`, `none` with another name, a name twice, a harness given to `--tool` and the reverse, an empty list, a configured version. 31, 32 and 33 names; a version of 32 and 33 characters, `@`, `@latest`, `@1;id`.
- The rendered script passes `bash -n`, has no address without a digest, and is below 1 MiB with all blocks.
- The script itself, with a local web server and a home directory of its own: a wrong digest, a file cut short, a server that stops sending, a block over its time, a full disk, two installations at once, a kill in the middle and then a second run, `dnf` that fails for one package.
- Launch: a wrong name launches nothing; a failing block stops before the Library and names the commands; `--no-wait-bootstrap` with the flags, with `none` and with the defaults; `--connect` after a failure.
- `TERM`: known in each of the four directories, unknown, empty, with `/` in it.
- An old configuration file with each of the four settings.
- One ignored test in `kleya-core` renders a choice and runs it in a local container. The CI job uses it, and so does whoever works on a block: it takes the names from the environment, so one block can be tried alone.
- By hand on a Node of each architecture, and on the smallest instance that Kleya can launch: the default, all harnesses together, and each harness started once.

---

## Merge plan

1. Apply each block to its page. The links to the new page then lead to `nodes/specs/08-tools-and-harnesses.md`, and those inside of it are adjusted to its place. Fold in the schema.
2. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

What this means for other proposed changes:

- **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** changes the same list of tools and decides "Settings for harnesses: None". Its block for `05-bootstrap-rendering.md` is on `main` already. This change replaces both.
- **[Shared cache of compiled results](2026-12-26-spaces_cache.md)** adds `sccache` to the template. It becomes a block, which `rust` brings.
- **[More AWS compute backends](2026-12-26-aws_compute_backends.md)** installs the "development environment" in a container. It installs only the base. A MicroVM image can run the same rendered script while it is built, so that its Nodes find the harnesses `there already`.
- **[Attach a Library](2026-12-26-node_library.md)** says that Kleya installs no harness and no runtime. The Library still does not. Its non-goal gets "as part of a Library".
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

- *Default harness.* **Claude Code alone.** The owner decided this. Codex is no longer installed unless it is named.
- *Naming a harness.* **Exactly the named ones, and several are possible.** The owner decided this. Claude Code is installed beside another harness only if it is named too.
- *First boot.* **Blocks that are chosen, and no terminal comfort.** The owner decided this: zsh, Oh My Zsh and tmux go, and languages and tools are options.
- *One mechanism.* **Blocks for tools and harnesses, new Nodes and running ones.** The owner asked for a composable `bash` script. It is one, but `kleya` runs it over the connection instead of in the user data, for the reasons in the table above.
- *Two flags.* **`--harness` and `--tool`.** With one flag, `--tool go` would have to remove Claude Code, or `--harness codex` would have to keep it.
- *Flag and configuration.* **The flag replaces the list.** Adding to it would need a way to take something away.
- *No vendor's installer.* **Kleya downloads the file itself.** The installers change without notice, edit start files of the shell, and most of them fetch the newest version.
- *A failed block stops the launch.* **One rule for named and for default blocks.** A job that starts `codex` without Codex would fail later and less clearly.
- *No list of installed blocks in `kleya status`.* **The programs are the truth.** A list would be wrong as soon as a harness updates itself or somebody deletes a file.

**Open questions**

- *Are `nodejs` and `uv` the right default tools?* Until now, every Node had GitHub CLI, Rust and Python 3.12 too. *Recommendation:* yes. Servers of a Library mostly start with `npx` or `uvx`, and everything else is one name away. Who opens pull requests from Nodes writes `default_tools = ["nodejs", "uv", "gh"]` once.
- *May harnesses update themselves?* The pin then holds only for the first start. *Recommendation:* yes, as today. Vendors turn off old versions, and Nodes live for a short time.
- *Harnesses on macOS?* All seven have a build for Apple silicon. *Recommendation:* not in this change. A Mac is somebody's computer, where the harness mostly exists already.
- *Should a launch that does not wait install something?* That needs a second mechanism in the user data. *Recommendation:* no.
- *Is Grok Build acceptable without a digest from its vendor?* Our own digest shows only that the file is the one that we saw. *Recommendation:* yes, because nobody gets it without naming it.
