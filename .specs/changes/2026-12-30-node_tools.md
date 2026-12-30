# Change: Languages and terminal tools for Nodes

**Status:** Proposed · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** nodes, bootstrap, `kleya`, `kleya-noded`

A Node will get Node.js, Python, Go, Java, .NET, Ruby, Rust or PHP by name, and also GitHub CLI, the C and C++ build tools, the terminal definition of Ghostty, and Rex. [mise](https://mise.jdx.dev) installs every language for which it has ready-made programs. PHP, for which it has none, comes from `dnf`. Nothing is compiled on a Node.

This is the second of three documents. [Choose the harnesses and tools of a Node](2026-12-30-node_harnesses.md) says how a tool is chosen, installed and repaired. This one only lists the tools and what is special about each. The two become part of the spec pages together.

---

## Motivation

A Node has the languages that somebody once wrote into the first-boot script: Node.js, Python and Rust. A repository in Go, Java, .NET, PHP or Ruby needs a job that installs them, and each operator writes that job again. The languages that are there cost time on every Node that does not need them.

The definition of the Ghostty terminal is installed on every Node, also for operators who use another terminal. Rex, which keeps a program on a Node running when the connection ends, needs an installation by hand and a machine document before `kleya node terminal` works.

---

## Affected spec pages

| Page | Change |
|---|---|
| `nodes/specs/08-tools-and-harnesses.md`, new with the [first document](2026-12-30-node_harnesses.md) | Add the tools |
| [`nodes/specs/02-machine-and-jobs.md`](../nodes/specs/02-machine-and-jobs.md) | Rex works without a machine document |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | Link to the settings of mise |

User documentation in the same delivery: [`docs/nodes.md`](../../docs/nodes.md), [`docs/configuration.md`](../../docs/configuration.md), [`docs/troubleshooting.md`](../../docs/troubleshooting.md) and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md).

---

## Proposed changes

### `.specs/nodes/specs/08-tools-and-harnesses.md` → Tools (Add, after "Harnesses")

> ## Tools
>
> | Name | Installs | Default version | From | Other versions |
> |---|---|---|---|---|
> | `nodejs` | Node.js with `npm` and `npx` | 24 | mise | `nodejs@22`, `nodejs@24.10.0` |
> | `python` | Python with `pip` | 3.14 | mise | `python@3.12` |
> | `go` | Go | 1.27 | mise | `go@1.26` |
> | `java` | Eclipse Temurin JDK | 25 | mise | `java@21` |
> | `dotnet` | .NET SDK | 10 | mise, and `libicu` from `dnf` | `dotnet@11` |
> | `ruby` | Ruby with Bundler | 4.0 | mise | `ruby@3.4` |
> | `rust` | Rust with `cargo`, `clippy` and `rustfmt` | stable | `rustup`; brings `build-tools` | `rust@1.100` |
> | `php` | PHP for the command line, common extensions, Composer | 8.5 | `dnf` | `php@8.1` to `php@8.6` |
> | `uv` | `uv` and `uvx` | pinned | archive | None |
> | `gh` | GitHub CLI | pinned | archive | None |
> | `build-tools` | `gcc`, `g++`, `make` | that of the image | `dnf` | None |
> | `ghostty` | Terminal definition `xterm-ghostty` | pinned | Kleya itself | None |
> | `rex` | [Rex](https://www.superlogical.com/rex) | pinned | archive | None |
>
> A default is the newest version with long-term support. For a language without that, it is the newest minor version that has been out for at least three months. Two follow another rule: Node.js stays at 24 as today (see the open questions), and Rust follows its stable channel. A default changes only with a release of Kleya. `24` means the newest 24.x.y that is at least a day old, which is a rule of mise.
>
> **Which source.** mise, if it has ready-made programs of the language for Amazon Linux 2023 on x86_64 and arm64. Otherwise the package of the distribution. No block compiles a language. The list of names is fixed in Kleya, and a name from outside, such as another plugin of mise, is refused.
>
> ### Languages from mise
>
> `nodejs`, `python`, `go`, `java`, `dotnet` and `ruby` are one block with different names. The first of them also installs mise into `~/.local/bin`, from the archive of one pinned release with one digest for each architecture. Kleya writes these files:
>
> | File | Content |
> |---|---|
> | `/etc/mise/conf.d/kleya.toml` | The settings below |
> | `/etc/mise/conf.d/kleya-<name>.toml` | The version of one language, under `[tools]` |
>
> | Setting | Why |
> |---|---|
> | `compile = false` for Node.js, Python and Ruby | A version without a ready-made program fails. mise would otherwise build it, and one line in a repository could keep a Node busy for a long time |
> | `disable_backends = ["asdf", "vfox"]` | Plugins of these two kinds run scripts from other repositories, and the one for PHP compiles it |
> | `untrusted_config = "skip"` for shims | See the table below |
> | `cli_telemetry_optout = true` for .NET | An agent cannot be asked |
> | `set_gobin = false` for Go | mise otherwise sets `GOBIN` to the directory of one version of Go, which is on no `PATH` |
>
> A Node of an earlier release has `node` in `kleya.toml`. The block first moves this line to `kleya-nodejs.toml`, so that its Node.js stays.
>
> mise reads `/etc/mise` with the lowest precedence, so a setting or version in `~/.config/mise/config.toml` replaces that of Kleya, and Kleya writes no configuration of mise in the home directory.
>
> **What is checked.** mise compares Node.js, Go and Java with the digest that the vendor or its catalog publishes, and Python and Ruby with the attestation of their builds on GitHub. .NET is installed by the script of Microsoft, which mise downloads. The script compares only the size of what it downloads, so the connection to Microsoft alone protects .NET.
>
> **Versions of a project.** A program that is started through a shim reads `mise.toml` and `.tool-versions` in its working directory and the directories above it:
>
> | The repository has | Effect of a program there, such as `node` |
> |---|---|
> | Only versions of tools (`.tool-versions`, or a `mise.toml` with only `[tools]`, `[tasks]` and `min_version`) | mise uses that version of this language, and downloads it at the first use. Without a network, or if there is no ready-made program of that version, the program fails. Other tools in the file are not installed, and tasks do not run |
> | A version of PHP | None. There is no shim for `php`, so the installed one runs. `mise install` there says that it does not have it |
> | A `min_version` above the installed mise | The program fails until somebody runs `mise self-update` |
> | Anything that can run code or change the environment (`[env]`, `[hooks]`, `[settings]`, `[plugins]`, `[wrappers]`, a version with `path:`) | mise skips this file, warns on stderr and uses the version of the user or of Kleya, until somebody runs `mise trust` there. If stdin and stderr are a terminal, it asks first whether to trust the file |
> | `.nvmrc`, `.python-version`, `.ruby-version` or `.java-version` | None |
> | `global.json` | `dotnet` picks among the installed SDKs. It installs none |
> | `mise.lock` | It can fix the version and the digest. Its URLs count only if the `mise.toml` is trusted |
>
> A repository can thus make the Node download a version, up to 700 MB for a .NET SDK, but only of a language whose shim exists.
>
> **Trust.** Commands that run code of the project by intent, such as `mise install` and `mise run`, trust its configuration by themselves. With `CI` set, every use of mise does, also a shim: `CI=1 node` runs what the `mise.toml` of the repository says. Kleya sets no `CI` and never runs `mise trust` in a repository, but a user, a machine document or an agent can. mise records trust on the host and by path, so each host of a Space decides for itself. Trust in the main checkout of a repository also holds in its Git worktrees.
>
> **Where the files are.** Languages, shims, caches and records of trust are in `~/.local/share/mise`, `~/.cache/mise` and `~/.local/state/mise`, outside of every mount. mise writes into a project only for `mise use` and `mise lock`, and into a `mise.lock` that is there already when it installs a version.
>
> **Special cases.**
>
> - **Python.** The image has its own `/usr/bin/python3`, and the shims come last on the `PATH`. The block therefore links `python`, `python3`, `pip` and `pip3` from `~/.local/bin` to the shims. Programs of the system name `/usr/bin/python3` in full and do not change.
> - **Go.** `go install` puts programs into `~/.local/bin`, because the block sets `GOBIN` with `go env -w`, unless the user has set it there. This works only with the setting `set_gobin` above.
> - **Java.** `JAVA_HOME` is not set for all programs, because it would win over the version of a project. Maven and Gradle find `java` on the `PATH`, and mise sets `JAVA_HOME` for what it starts itself. Who needs a fixed one writes it into `env` of the [machine document](../nodes/specs/02-machine-and-jobs.md). Maven and Gradle are not installed: projects bring them as `mvnw` and `gradlew`.
> - **.NET.** All SDKs share one directory. The block writes it into `/etc/dotnet/install_location`, where a compiled program looks for its runtime.
> - **Extensions in C.** Gems, Python packages and Node.js modules with C code that have no ready-made build need `build-tools`. It is not added by itself, because most projects do without it.
>
> ### Rust
>
> `rustup` is itself the manager of versions, and a project names its own in `rust-toolchain.toml`. The block downloads a pinned `rustup-init`, checks its digest, and installs the minimal profile with `clippy` and `rustfmt`. `rustup` checks each part against the digests of its release list.
>
> ### Languages from `dnf`
>
> `php` installs `php<version>-cli` with the extensions `mbstring`, `xml`, `intl`, `pdo`, `mysqlnd`, `pgsql`, `zip`, `bcmath`, `sodium` and `process`, and `composer`. Amazon Linux 2023 has no `sodium` for PHP 8.1, so `php@8.1` comes without it. Up to 8.4, `opcache` is a package too. PHP 8.5 and later contain it. `dnf` checks the signature of each package.
>
> - **Versions.** Those that Amazon Linux 2023 has. Another one is refused by `kleya` (`2`) before anything is launched: `php 7.4 is not in Amazon Linux 2023. It has 8.1, 8.2, 8.3, 8.4, 8.5 and 8.6`. The full version is that of the package, so `php@8.4.2` is refused too.
> - **One version for each Node.** The packages of two versions exclude each other. If another one is there, the block fails and names the `dnf` command that removes it. Two projects with different versions need two Nodes or containers.
>
> ### Ghostty
>
> `ghostty` writes the definition of `xterm-ghostty` into `~/.terminfo` with `tic`. A launched Node has `tic`, because the packages of Git bring `ncurses`. On a host without it, the block fails and names the package. It needs no `sudo`. On a Node without this block, Ghostty is treated as [`xterm-256color`](../nodes/specs/03-process-io-and-terminals.md#environment-of-programs), in which most things work; missing are for example coloured and curly underlines. Shells and programs that run already keep their `TERM`, and new ones get the right one. Programs that are started with `sudo` do not find it, because `root` has another home directory: `sudo TERM=xterm-256color vim …`.
>
> ### Rex
>
> `rex` puts the program of a pinned release into `~/.local/bin`. It installs no service: `rex new` starts a server when none runs. With the block, `kleya node terminal dev -- claude` works at once, without a machine document, and prints the ID of the session.
>
> - **Looking into a session.** `kleya node exec dev -- rex ls` lists the sessions, `rex capture -s ID` prints the screen of one, and `rex send --submit -s ID 'TEXT'` types into it. Rex has no command that shows a whole session inside another terminal. That takes its app.
> - **How long a session lives.** The server belongs to the control group of `kleya-noded`. It survives the end of a connection, and ends when `kleya-noded` restarts or is updated.
> - **From the Rex app.** The app connects over SSH, which is off on a launched Node, or over a listener such as Tailscale, which the operator would have to set up. It cannot reach the Node through Kleya.
> - **Terms.** Rex is not open source. Its [licence agreement](https://www.superlogical.com/terms) says: "By downloading, installing or using the Software, you have indicated that you understand this Agreement and accept all of its terms." Who names `rex` does that. Kleya hands on no copy, and the Node downloads it from the vendor.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Terminal adapters (`TerminalAdapter`) (Add, at the end)

> **Without an adapter.** If the machine document has no `terminal` and a program `rex` is on the `PATH`, `kleya-noded` uses the adapter `{"name": "rex", "launch": ["rex", "new", "--json", "--shell=none", "--"], "result": "rex-json"}`. A `terminal` in the document always wins. Without both, the reason ends with `install rex with: kleya node install dev rex`.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Assumptions (Modify)

Current text:

> Optional external terminals such as Rex are installed independently on the target host before `kleya node terminal` invokes them.

Becomes:

> External terminals are on the target host before `kleya node terminal` invokes them. Rex can be installed as a [tool](#specsnodesspecs08-tools-and-harnessesmd--tools-add-after-harnesses), and others by the operator.

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Environment of programs (Modify)

The link at "commands that mise installs" leads to [Tools](#specsnodesspecs08-tools-and-harnessesmd--tools-add-after-harnesses) on the new page.

Current text:

> The settings of mise that Kleya writes are only on Nodes that it has launched in AWS.

Becomes:

> The settings of mise that Kleya writes are only on Nodes on which it has installed a language.

---

## Type changes

None. The names and versions are those of `ToolChoice` in the [first document](2026-12-30-node_harnesses.md#type-changes). `kleya` knows which of them exist.

---

## Implementation notes

### Each language against the rule

Checked on 2026-12-30 with the documentation and release lists of mise and the package lists of Amazon Linux 2023, for x86_64 and arm64. Sizes are for arm64, download and unpacked.

| Language | Ready-made in mise | Size | In `dnf` | Result |
|---|---|---|---|---|
| Node.js | Yes, from [nodejs.org](https://mise.jdx.dev/lang/node.html) | 58 MB, 198 MB | 20, 22, 24, 26 | mise |
| Python | Yes, [python-build-standalone](https://mise.jdx.dev/lang/python.html) | 30 MB, 76 MB | 3.11 to 3.15 | mise |
| Go | Yes, from [go.dev](https://mise.jdx.dev/lang/go.html) | 65 MB, 239 MB | 1.26 | mise |
| Java | Yes, [several vendors](https://mise.jdx.dev/lang/java.html) | 140 MB, 316 MB | Corretto 11, 17, 21 to 27 | mise |
| .NET | Yes, [Microsoft's script](https://mise.jdx.dev/lang/dotnet.html) | 235 MB, 677 MB | 6, 8 to 11 | mise |
| Ruby | Yes, [`jdx/ruby`](https://mise.jdx.dev/lang/ruby.html), built for old versions of glibc | 120 MB, 422 MB | 3.2, 3.4, 4.0 | mise |
| Rust | mise calls `rustup` | 120 MB | 1.100 | `rustup` directly, see the open questions |
| PHP | No. Both plugins, [asdf-php](https://github.com/mise-plugins/asdf-php) and [vfox-php](https://github.com/mise-plugins/vfox-php), compile it | Under 30 MB, about 110 MB | 8.1 to 8.6 | `dnf` |

A default Node has a disk of 100 GiB. On the smallest one, 8 GiB, two languages and two harnesses can already be too much, and the installation then says so before it begins. The first language also brings mise itself.

The ready-made programs run with glibc 2.34, which Amazon Linux 2023 has. Those of Python and Ruby need 2.17, .NET 2.27 and Node.js 2.28. Go needs none. What Temurin needs was not looked up, so the container shows it. With `compile = false`, mise has no way left to compile Node.js, Python or Ruby. For Go, Java and .NET it has no such way at all.

### Other tools

| Tool | Version | Download | Source |
|---|---|---|---|
| `uv` | 0.14.0 | 17 MB | GitHub release, with digest |
| `gh` | 2.108.0 | 14 MB | GitHub release, with digest |
| `rust` | `rustup-init` 1.29.4 | | `static.rust-lang.org`, with digest |
| `build-tools` | | 94 MB, 312 MB unpacked | `dnf` |
| `rex` | 1.0.1 | 19 MB | [Vendor's release list](https://blob.superlogical.com/api/releases/rex/stable), with digest. The address has the commit, so it does not change |
| `mise` | 2026.12.19 | 80 MB, 211 MB unpacked | GitHub release, with digest, as today |

### Entry points

- The table of blocks in `kleya-core` from the first document. A language of mise is one line there: name, name in mise, default version, extra packages.
- [`session.rs`](../../crates/node-daemon/src/session.rs), `execute_terminal`, for the adapter of Rex.
- [`ghostty.terminfo`](../../crates/kleya-bootstrap-assets/assets/ghostty.terminfo) stays where it is, and goes into the script only with its block.

### Pull requests

They are part of the [list in the first document](2026-12-30-node_harnesses.md#pull-requests), and each can be released:

| There | Blocks | Also |
|---|---|---|
| 2 | `nodejs`, `uv` | The settings of mise and the move of the old file |
| 3 | `python`, `rust`, `gh`, `build-tools`, `ghostty` | The joint call of `dnf` |
| 6 | `go`, `java`, `dotnet`, `ruby`, `php` | |
| 6, on its own | `rex` | The adapter |

### Tests

- Snapshots of each block, of all languages together, and of two languages with packages: one call of `dnf`.
- In the container on both architectures: the version command of each language, and a small program that is built and run. `go install` through the shim puts its program into `~/.local/bin`; `gem install` of a gem in Ruby, `composer --version`, a compiled .NET program started by its path, `python3` in a login shell and from `kleya-noded`.
- A repository with `.tool-versions` for a version without a ready-made program, for PHP, and for a second version of an installed language. None starts a compiler.
- A second run with another version, and one without a version, which changes nothing; a Node with the `kleya.toml` of an earlier release keeps its Node.js when `python` is added; `php@8.4` where 8.5 is; a host without `dnf`, and one without `sudo`.
- Versions: `java@21`, `java@21.0.2`, `php@8.5`, `php@8.7`, `php@8.4.2`, `uv@0.14`, `java@temurin-21`.
- The adapter: no document and no `rex`, no document with `rex`, a document with another terminal.
- By hand, on a Node: a session of Rex, read and written after the connection has ended, and a terminal in Ghostty before and after the block.

---

## Merge plan

1. Merge together with [the first document](2026-12-30-node_harnesses.md#merge-plan), which creates the page and removes the section on Node.js from `05-bootstrap-rendering.md`. Its decisions *Source of Node.js*, *Version of mise*, *Untrusted configuration* and *Node.js without a binary* move to the new page.
2. Apply the blocks and adjust the links inside of the new page to its place.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

- **[New Nodes get Node.js from mise](merged/2026-12-28-node_mise.md)** is where the settings and the table on repositories come from. They hold for all languages now.
- **[Shared cache of compiled results](2026-12-26-spaces_cache.md)** needs `sccache`, which `rust` then brings.

---

## Assumptions and open questions

**Assumptions**

- mise reads every file in `/etc/mise/conf.d/`, as [its documentation](https://mise.jdx.dev/configuration.html) says. A link in `~/.local/bin` to a shim works like the shim, as its source says. Both are also tried in the container before the blocks are merged.
- The hosts from which mise gets its lists can be reached, above all `mise-versions.jdx.dev`. For most languages it asks the vendor if this one does not answer, but not for the list of Python builds.
- `java@25` without a vendor means Temurin in the block, whatever the default of mise is.
- Rex was not started on a Node for this document. What it says about Rex comes from its documentation and its installer.

**Decisions**

- *Source of the languages.* **mise where it has ready-made programs, `dnf` for the others.** The owner decided this. Nothing is compiled on a Node. Rust is the exception, see the open questions.
- *Which languages.* **Node.js, Python, Go, Java, .NET, PHP, Ruby and Rust, all by choice.** The owner decided this.
- *Ghostty and Rex.* **Ordinary tools, off by default.** The owner asked for both as options. That they are off by default follows from the owner's wish for headless Nodes.
- *Vendor of Java.* **Temurin.** Amazon Corretto is as good, but projects and CI outside of AWS mostly name Temurin. A version with a vendor in `mise.toml` of a project works.
- *Composer, but not Maven or Gradle.* **What a project cannot bring itself.** `mvnw` and `gradlew` are in the repository. Composer has nothing like it.
- *`build-tools` in place of the group "Development Tools".* **Three packages.** The group also has editors, version control and tools to build packages.
- *Ghostty in the home directory.* **`~/.terminfo`, not the directory of the system.** It works on hosts without `sudo` and needs no `ncurses` package. The price is the special case of `sudo`.
- *No service for Rex.* **It starts when it is used.** A service of the user would outlive `kleya-noded`, but it would need `sudo` for lingering and would run outside of the limits on memory.

**Open questions**

- *Rust from `rustup`, and neither from mise nor from `dnf`?* The owner's rule names only these two. mise installs Rust by calling `rustup`, so it would be one more layer. `dnf` has one version, 1.100. Projects name theirs in `rust-toolchain.toml`, which only `rustup` reads. *Recommendation:* `rustup` directly.
- *.NET without a digest?* mise runs a script that Microsoft serves, and nobody checks a digest. The packages of `dnf` are signed and about half as large, 100 MB to download and 360 MB on the disk, for .NET 6 and 8 to 11. But a project could then not bring a version that Amazon Linux lacks. *Recommendation:* mise, by the rule of the owner. If the missing check is a reason against it, .NET is the one language to move to `dnf`.
- *Node.js 24 or 26?* Both have long-term support, 24 until April 2028 and 26 until April 2029. *Recommendation:* 24 as today, and 26 in a pull request of its own.
- *Should `gh` be a default tool?* See the [first document](2026-12-30-node_harnesses.md#assumptions-and-open-questions).
- *Is Rex worth a block while its app cannot reach the Node?* A session then survives a connection, but can only be read and written with `rex capture` and `rex send`. *Recommendation:* yes. It is a pinned file and a default adapter, and costs nothing for those who do not name it.
