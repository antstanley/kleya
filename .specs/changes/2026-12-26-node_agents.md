# Change: Start an agent on a Node in one step

**Status:** Proposed · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, spaces, cli, credentials

`kleya creds store agent` will keep the login of a coding agent on the operator's machine, and `kleya node harness --preset agent` will hand it to one program on a Node, in memory only. Nodes will have Codex beside Claude Code, a Space will be mounted on a Node by default, and `kleya` on a Node will find its daemon. Commits in `kleya space exec` will be signed and will have the operator as author.

---

## Motivation

Running a coding agent on a Node is a main use of Nodes. With v0.1.0-rc.8 none of the necessary steps worked without help:

- **The agent has no login.** `kleya node harness dev --pty -- claude` starts Claude Code with an empty environment and its login screen. `kleya space creds sync --preset agent` accepts only an item that its issuer has signed, or a plugin `kleya-auth-agent` that the user writes first. A subscription token from `claude setup-token` has no signature.
- **A token in the environment is not enough for the interactive program.** Claude Code 2.1.358 with `CLAUDE_CODE_OAUTH_TOKEN` and an empty home directory still asks for a theme and a login method. With `hasCompletedOnboarding` in `.claude.json` it goes on to the question whether the folder is trusted.
- **Codex is not installed**, although the documentation uses `codex exec` as an example. The failure says `program not found` without a name.
- **The Space is not there.** `kleya launch --space` and `kleya node harness --space` attach the Space and do not mount it, because the request has no mountpoint. The [orchestration page](../cli/specs/03-provisioning-and-orchestration.md) says that they mount `~/space/<space>`, and `docs/spaces.md` says that nothing is mounted without `--mountpoint`.
- **`kleya` on a Node looks for the wrong daemon.** The daemons use `/run/kleya`. A program started by `kleya-noded` has neither `XDG_RUNTIME_DIR` nor `KLEYA_RUNTIME_DIR`, so `kleya` there looks in `~/.config/kleya/run`. `kleya cap list` shows everything as stopped, and `kleya space exec` fails with `io: No such file or directory`.
- **Commits in `kleya space exec` fail.** Three things are wrong at once. `gpg.ssh.program` is `kleya-space-sign-commit`, which no installation has. Git calls it with `-U`, which `kleya space sign-commit` refuses as an unknown option. And that command wants `KLEYA_WORKSPACE`, while the environment has `KLEYA_SPACE_WS`.
- **Commits have an invented author**, `kleya-space-<ws> <<ws>@<space>.kleya.invalid>`, unless `space init` was given both `--author-name` and `--author-email`. The `git` preset cannot correct this, because `handle_exec_env` writes the invented author over it.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Source `operator-token`, delivery to one program |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | Environment of programs, credentials of a run |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Control request `run-credentials` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Codex, first start of Claude Code |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Signing program |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Author and environment of `exec` |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Default mountpoint, author at `init` |
| [`02-cli-surface.md`](../02-cli-surface.md) and [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya creds`, `--preset`, `--no-mount` |
| [`canonical-types.schema.json`](../canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json) and [`spaces`](../spaces/specs/canonical-types.schema.json) | Fold in [Type changes](#type-changes) |

User documentation: a section "Run a coding agent" in [`docs/getting-started.md`](../../docs/getting-started.md) with exactly the commands of [What the user does](#what-the-user-does); [`docs/credentials.md`](../../docs/credentials.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md) (`KLEYA_WORKSPACE` goes), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its `evals/evals.json`.

Two parts belong to other change specs. [Library](2026-12-26-node_library.md) covers skills, MCP servers, plugins and their credentials. [Cache](2026-12-26-spaces_cache.md) makes `kleya node harness --space` and `kleya launch --space --connect` run through `kleya space exec --chdir`, so that the program starts in the workspace with the environment of the Space.

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/11-credentials-and-sso.md` → Built-in sources (Add)

A row in the table:

> | `operator-token` | agent | A login that the operator has stored with `kleya creds store agent`. It needs no binding and is used if neither a plugin nor a binding for `agent` exists |

### `.specs/11-credentials-and-sso.md` → Stored logins of coding agents (Add)

A new section after "Session provider contract":

> ## Stored logins of coding agents
>
> `kleya creds store agent [--variable NAME]` asks for a token on the terminal without showing it, or reads one line from stdin if that is not a terminal. `NAME` is a variable of the `agent` preset and defaults to `CLAUDE_CODE_OAUTH_TOKEN`, the token that `claude setup-token` prints. A token is 1 to `AGENT_TOKEN_BYTES_MAX` (8,192) printable ASCII characters without spaces. There is one stored login, and storing another replaces it. `kleya creds remove agent` deletes it. Neither prints the token.
>
> | System | Place |
> |---|---|
> | macOS | Keychain, service `dev.kleya.creds.agent`, account `operator` |
> | Linux | `~/.config/kleya/creds/agent.json` (`0600` in a `0700` directory) |
>
> `describe` returns `<NAME>:<fingerprint>` as the identity. The fingerprint is the first 16 hexadecimal digits of the BLAKE3 digest of the token, so that the operator can tell two tokens apart. The issuer offers no way to ask whose token it is, so `verified` means only that the operator stored it on this machine.
>
> **Expiry.** The issuer does not say when such a token ends, and Kleya does not claim to know. `expires` is the time at which Kleya wipes its copy: `AGENT_DELIVERY_SECONDS` (86,400) after `issue`. This is the one exception from the rule that a source must have an authoritative expiry. The consent question therefore says what a Node can do with the token:
>
> ```text
> Send CLAUDE_CODE_OAUTH_TOKEN (3f2a91c04b1d7e55) to node 'dev'? Programs there can read it, and it works until its issuer ends it [y/N]
> ```
>
> ## Credentials for one program
>
> `kleya node harness HANDLE --preset PRESET` authorizes the presets like `kleya space creds sync` and delivers the `SessionPacket` to `kleya-noded` for this one program:
>
> 1. `kleya` checks that the Node is ready, asks for consent and gets the values.
> 2. It sends `run-credentials` with a random identifier in `CoreFrame::CapabilityControl` over `kleya/core/1`, whose session is post-quantum authenticated.
> 3. The `Run` request names the identifier. `kleya-noded` puts the values into the environment of the program and forgets them.
>
> `kleya-noded` never writes the values to a file or log. It wipes a packet that no `Run` has named within `RUN_CREDENTIALS_SECONDS` (60), and holds at most `RUN_CREDENTIALS_MAX` (16). The program and everything that it starts can read the values for as long as they run. Kleya cannot take them back, and `kleya node revoke` does not either.
>
> For programs that start without a person at the terminal, `kleya space creds sync <space> --preset agent --node <handle>` asks once. Programs in `kleya space exec` on that Node then get the login until the packet expires.

### `.specs/11-credentials-and-sso.md` → Preset table (Modify)

Current text:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` or `OPENAI_API_KEY` |

Becomes:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` or `OPENAI_API_KEY` |

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Environment (Add)

A new section after "Pipe and PTY rules":

> ## Environment of programs
>
> A program starts with these variables and no others from the daemon. Later rows replace earlier ones:
>
> | Source | Variables |
> |---|---|
> | `kleya-noded` | `HOME`, `USER`, `LANG`, `PATH`, `TERM` with a PTY, and `KLEYA_RUNTIME_DIR` with the runtime directory of the daemon, so that `kleya` on the Node reaches the same daemons |
> | `RemoteMachine.env`, then `RemoteJob.env` | As configured |
> | Credentials of the run | Those of `--preset` |
>
> If a program is not found, the reason names it and the `PATH`: `program 'codex' not found in /home/ec2-user/.local/bin:…`.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Add)

To the section that [Library](2026-12-26-node_library.md) adds, or as a new section if this is merged first:

> `run-credentials` stores a `SessionPacket` under an identifier for one later `Run`, as described in [Credentials for one program](../11-credentials-and-sso.md). It is accepted only from the paired controller, not from processes on the Node.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, Codex, and optionally `xterm-ghostty` terminfo via `tic`. If `~/.claude.json` does not exist, it creates one with `hasCompletedOnboarding`, because Claude Code otherwise shows its login screen even if the environment has a token. Another harness is installed by a `RemoteJob` into `~/.local/bin`, which is on the `PATH` of programs.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (Modify)

Current text:

> `gpg.ssh.program` invoking `kleya space sign-commit`

Becomes:

> `gpg.ssh.program` with the path of the running `kleya`

And after that bullet:

> - **The signing program.** Git accepts one executable there, without arguments, and calls it like `ssh-keygen`. `kleya` therefore treats a first argument `-Y` as `kleya space sign-commit -Y`. `kleya space exec` names its own executable in `exec-env`, so no further file has to be installed. `sign-commit` accepts every option that Git passes: `-U` (the key is in an agent), which it ignores for `sign`, and `-O`, which it passes to `ssh-keygen` for the other operations. Space and workspace come from `KLEYA_SPACE` and `KLEYA_SPACE_WS`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Consumption (Modify)

Current text:

> injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, and wires `kleya space sign-commit` (`KLEYA_SPACE`, `KLEYA_WORKSPACE`, `GIT_CONFIG_*`, `JJ_CONFIG`) for `git` and `jj` when `commit_signing` is enabled

Becomes:

> injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, and wires the [signing program](02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj) (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`) for `git` when `commit_signing` is enabled

And as a new bullet:

> - **Author.** Each of name and email comes from the `git` preset if that was synced, or else from `SpaceConfig.author_template`, or else is `kleya-space-<ws>` and `<ws>@<space>.kleya.invalid`. In the last case `kleya space exec` says on stderr that commits get an invented author, and how to change that. `JJ_USER` and `JJ_EMAIL` have the values of the author.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space init` (Add)

> Without `--author-name` and `--author-email`, `init` takes `user.name` and `user.email` from the global Git settings of the user as `author_template`, if both exist. stdout ends with `commits are made as 'Name <email>'`, or with `no author: commits get an invented one` and the two options. `{workspace}` in either is replaced only if it was given as an option.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → Mountpoint on a Node (Add)

After "Default lease mode":

> **Mountpoint on a Node.** `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` mount the Space where it was mounted there before, or else at `~/space/<name>` of the Node's user, which `kleya-spaced` resolves. `--mountpoint <PATH>` of `kleya space attach` replaces that. `kleya space attach --no-mount` attaches the Space without a mount, for a Node that may not mount or that only serves chunks to others. A Space that is mounted already stays where it is.

### `.specs/02-cli-surface.md` → Commands (Add)

> ```text
> kleya creds store agent [--variable NAME]
> kleya creds remove agent
> kleya node harness HANDLE [--preset PRESET]... [--pty] [--space SPACE ...] -- ARGV...
> kleya space attach NAME --node HANDLE [--mountpoint PATH | --no-mount] ...
> ```
>
> `--preset` needs a terminal for the consent. Without a stored login it exits `2` and prints both commands that make one. A refused consent is `10`, and nothing is started.

`kleya creds` also gets a row in the table of [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md): no provider, no daemon.

---

## Type changes

`canonical-types.schema.json`: `SessionSource.provider` stays as it is, because `operator-token` cannot be bound.

`nodes/specs/canonical-types.schema.json`: the `run` request gets an optional field, and `NodeControlRequest` a variant:

```json
{
  "$defs": {
    "RunCredentialsId": {
      "type": "string",
      "pattern": "^[0-9a-f]{64}$",
      "description": "Optional field credentials of the run request. Names a packet that was stored with run-credentials."
    },
    "RunCredentials": {
      "type": "object",
      "additionalProperties": false,
      "required": ["kind", "id", "packet"],
      "properties": {
        "kind": { "const": "run-credentials" },
        "id": { "$ref": "#/$defs/RunCredentialsId" },
        "packet": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket" }
      }
    }
  }
}
```

`spaces/specs/canonical-types.schema.json`: `attach-grant` gets `headless`, which excludes `mountpoint`, and `exec-env` gets `sign_program`:

```json
{
  "headless": { "type": "boolean", "default": false },
  "sign_program": { "type": "string", "pattern": "^/", "maxLength": 4096 }
}
```

---

## Implementation notes

### What the user does

Once on the own machine:

```bash
claude setup-token          # sign in in the browser and copy the token that it prints
kleya creds store agent     # paste it
```

For each new Node:

```bash
kleya launch --name dev
kleya node harness dev --pty --preset agent -- claude
```

With a Space:

```bash
kleya node harness dev --pty --preset agent --space work --ws agent-1 -- claude
```

For agents that are started by scripts or other agents:

```bash
kleya space creds sync work --preset agent --node dev      # asks once, valid for 24 hours
kleya node harness dev --space work --ws agent-1 -- claude -p "…"
```

The last form gets the login only once `node harness --space` runs through `kleya space exec` ([Cache](2026-12-26-spaces_cache.md), its pull request 2).

### Pull requests

Each is independent unless it says otherwise.

1. **Find the daemon.** `Settings::resolve` in `crates/node-daemon/src/process.rs` gets the runtime directory of the session context. `space/status.rs` calls `spaces_state_dir(false)`; it takes the Node's directory if the runtime directory is `/run/kleya`.
2. **Sign commits.** The rewrite of a first argument `-Y` in `main.rs`, the two options, the variable, and `sign_program` in `exec-env`. `--sign-program` of `kleya-spaced`, `DEFAULT_SIGN_PROGRAM` and `KLEYA_WORKSPACE` are removed.
3. **Author.** `space init` and `handle_exec_env`.
4. **Mount by default.** `AttachOptions::to_enter` and the resolution in `finish_attach` of `service/attach.rs`.
5. **Harnesses on Nodes.** The template, its snapshots and the message for a missing program. Codex is installed with `curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh`. The test of the space left in the user data stays green.
6. **Stored login.** `kleya creds`, the source `operator-token`, and with it `kleya space creds sync --preset agent`.
7. **`--preset` on `node harness`.** After 6. Uses `NodeControlRequest`, which the Library adds as well; the first of the two to be merged brings it.

### Tests

- Commit signing end to end with real Git in `kleya space exec` against a loopback daemon: `git commit`, `git verify-commit` and `kleya space verify-commit`. The present tests call the shim directly and so missed all three faults.
- A program started by a loopback `kleya-noded` runs `kleya cap list` and sees the capabilities as running.
- Author: each source, a `git` preset with only one of the two fields, and the hint.
- Attach: default mountpoint, earlier mountpoint, `--no-mount`, and a Space that is already mounted.
- `creds store`: a token of 0, 1, 8,192 and 8,193 characters, with a space and with a line feed; stdin and terminal; mode of the file; replacing and removing.
- Credentials of a run: used once; a second `Run` with the same identifier fails; wiped after 60 seconds with a paused clock; 16 and 17 packets; refused from a local process. A marker value is searched in the state directory, the logs and all output.
- `docs/e2e-aws.md` gets the four commands for a new Node as a manual step, with `claude -p` and `codex --version`.

---

## Merge plan

- **Order:** 1 to 5 can be merged at once and make agents usable with `kleya space creds sync` and a plugin. 7 needs 6.
- **Existing Spaces:** an author can be added as `author_template` in `~/.config/kleya/spaces/<name>.json`, and reaches a Node with the next attach.
- **Other change specs:** [Library](2026-12-26-node_library.md) refuses variables of the `agent` preset for MCP servers, so the two never set the same variable. [Repositories in a Space](2026-12-26-space_repository.md) needs pull request 1 to be used on a Node.

---

## Assumptions and open questions

**Assumptions**

- `claude setup-token` gives a token that is valid for one year, works with a subscription, and is read from `CLAUDE_CODE_OAUTH_TOKEN`, as the documentation of Claude Code says. It is not read with `--bare`.
- `hasCompletedOnboarding` is not documented. If a later version ignores it, the interactive program shows its login screen again, and `claude -p` still works.
- `codex exec` reads `CODEX_API_KEY`. The interactive Codex does not take a key from the environment. It needs `codex login --device-auth` on the Node, which stores a login in `~/.codex/auth.json` there.
- The installer of Codex puts the program into `~/.local/bin`. Pull request 5 checks this on a Node.

**Decisions**

- *How a program gets its login.* **For one program, from the operator's machine, in memory.** A login file on the Node would outlive the work and would be in every image or backup of the disk.
- *A token without a known expiry.* **Allowed for coding agents, with a clear question.** Subscriptions offer nothing shorter that works without a browser on the Node. Kleya limits how long it keeps its own copy and says that this does not end the token.
- *A signature for the stored login.* **None.** The signature protects against an item that somebody else put into a store. Here the operator pastes the token into `kleya`.
- *Channel for the values.* **`kleya/core/1`, not the `Run` request.** All secrets that Kleya sends to a Node take this way.
- *Settings for harnesses.* **None.** Claude Code and Codex are installed like the other tools of the template.
- *Path of the signing program.* **The running `kleya`.** A wrapper script or link would be one more file to install, update and trust on each system.

**Open questions**

- *May a program start with a stored login without a question at the terminal?* An orchestrating agent cannot answer one. **Recommendation:** not in this change. `kleya space creds sync` asks once for 24 hours, which covers unattended starts and keeps the decision with a person.
- *More than one stored login, for Claude Code and Codex side by side?* The `agent` preset allows one variable. **Recommendation:** wait until somebody needs both on one Node. Then split `agent` into one preset for each harness, because sending both to every program gives each more than it needs.
- *Signatures of `jj` commits.* The canonical pages say that `exec` configures `jj` to sign through `JJ_CONFIG`. No code does, and this change removes the claim from [`04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) only. **Recommendation:** a change of its own that first finds out how to add settings without replacing those of the user, and until then a note in [`02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) that `jj` commits are not signed.
