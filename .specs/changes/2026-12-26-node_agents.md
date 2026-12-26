# Change: Start an agent on a Node in one step

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, spaces, cli, credentials

`kleya creds store agent` will keep the login of a coding agent on the operator's machine, and `kleya node harness --preset agent` will hand it to one program on a Node, in memory only. With `kleya creds approve agent` the operator will allow that for new Nodes in advance, for a limited time, so that an agent can replace a reclaimed spot Node with nobody at the terminal. Nodes will have Codex beside Claude Code, a Space will be mounted on a Node by default, and `kleya` on a Node will find its daemon. `kleya node harness --space` and `kleya launch --space --connect` will start in the workspace with everything that the Space provides, credentials that end by themselves will reach Nodes that are launched later, and commits there will be signed and have the operator as author.

---

## Motivation

Running a coding agent on a Node is a main use of Nodes. With v0.1.0-rc.8 none of the necessary steps worked without help:

- **The agent has no login.** `kleya node harness dev --pty -- claude` starts Claude Code with an empty environment and its login screen. `kleya space creds sync --preset agent` accepts only an item that its issuer has signed, or a plugin `kleya-auth-agent` that the user writes first. A subscription token from `claude setup-token` has no signature.
- **A token in the environment is not enough for the interactive program.** Claude Code 2.1.358 with `CLAUDE_CODE_OAUTH_TOKEN` and an empty home directory still asks for a theme and a login method. With `hasCompletedOnboarding` in `.claude.json` it goes on to the question whether the folder is trusted.
- **Codex is not installed**, although the documentation uses `codex exec` as an example. The failure says `program not found` without a name.
- **The Space is not there.** `kleya launch --space` and `kleya node harness --space` attach the Space and do not mount it, because the request has no mountpoint. The [orchestration page](../cli/specs/03-provisioning-and-orchestration.md) says that they mount `~/space/<space>`, and `docs/spaces.md` says that nothing is mounted without `--mountpoint`.
- **The program starts in the wrong place.** Both commands run it in the home directory with the plain environment of `kleya-noded`, without the credentials, the author and the watch over the lease that `kleya space exec` gives. `kleya space exec` itself starts the program in the current directory, not in the workspace.
- **Synced credentials reach one host only.** `kleya space creds sync --persist-s3` writes `grants/current.sealed`, and no code reads it to use it. A peer that gets `AnnounceCredentials` ignores it (`content.rs` in `crates/space-daemon/src`). So each new Node needs a person at a terminal, and a replacement for a reclaimed spot Node cannot start an agent. A stored login must not go to the bucket at all, so it needs another way to do without that person.
- **`kleya` on a Node looks for the wrong daemon.** The daemons use `/run/kleya`. A program started by `kleya-noded` has neither `XDG_RUNTIME_DIR` nor `KLEYA_RUNTIME_DIR`, so `kleya` there looks in `~/.config/kleya/run`. `kleya cap list` shows everything as stopped, and `kleya space exec` fails with `io: No such file or directory`.
- **Commits in `kleya space exec` fail.** Three things are wrong at once. `gpg.ssh.program` is `kleya-space-sign-commit`, which no installation has. Git calls it with `-U`, which `kleya space sign-commit` refuses as an unknown option. And that command wants `KLEYA_WORKSPACE`, while the environment has `KLEYA_SPACE_WS`.
- **Commits have an invented author**, `kleya-space-<ws> <<ws>@<space>.kleya.invalid>`, unless `space init` was given both `--author-name` and `--author-email`. The `git` preset cannot correct this, because `handle_exec_env` writes the invented author over it.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Source `operator-token` and its exception from the expiry rule, delivery to one program, blanket approval |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | Environment of programs, credentials of a run |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Control request `run-credentials` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Codex, first start of Claude Code |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Signing program, no claim about `jj` |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Author and environment of `exec`, credentials for all hosts |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Default mountpoint, author at `init`, where `exec` starts |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | How a shell or harness enters a workspace, login at a launch |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Consent for the login before a launch |
| [`07-error-model.md`](../07-error-model.md) | `10` if nobody can be asked and no approval covers the delivery |
| [`02-cli-surface.md`](../02-cli-surface.md) and [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya creds`, `--preset`, `--no-mount`, `--ttl-hours` |
| [`nodes`](../nodes/specs/canonical-types.schema.json), [`spaces`](../spaces/specs/canonical-types.schema.json) and [`cli`](../cli/specs/canonical-types.schema.json) schemas | Fold in [Type changes](#type-changes) |

User documentation: a section "Run a coding agent" in [`docs/getting-started.md`](../../docs/getting-started.md) with exactly the commands of [What the user does](#what-the-user-does); [`docs/credentials.md`](../../docs/credentials.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md) (`KLEYA_WORKSPACE` goes), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its `evals/evals.json`.

*Library* (`2026-12-26-node_library.md` on the branch `spec/node-library`) covers skills, MCP servers, plugins and their credentials.

**This change spec carries the way into a workspace.** *Cache* (`2026-12-26-spaces_cache.md` on the branch `spec/spaces-cache`) plans the same in its pull request 2, with an option `--chdir`. It is needed here first and does not depend on the cache. Cache drops that pull request and `--chdir`, and keeps the variables that it adds to `exec-env`. The option `--no-watch` has the same name and meaning in both, except that here a program is still not started in a workspace that is already lost.

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Add)

A row in the table **Built-in sources**:

> | `operator-token` | agent | A login that the operator has stored with `kleya creds store agent`. It needs no binding and is used if neither a plugin nor a binding for `agent` exists |

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the paragraph on dedicated items, current text:

> Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret.

Becomes:

> Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret. The source `operator-token` has rules of its own, described in "Stored logins of coding agents". It needs no attestation, and its token never goes to a bucket.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Add)

Three new sections after this one:

> ## Stored logins of coding agents
>
> `kleya creds store agent [--variable NAME]` asks for a token on the terminal without showing it, or reads one line from stdin if that is not a terminal. `NAME` is a variable of the `agent` preset and defaults to `CLAUDE_CODE_OAUTH_TOKEN`, the token that `claude setup-token` prints. A token is 1 to `AGENT_TOKEN_BYTES_MAX` (8,192) printable ASCII characters without spaces. There is one stored login, and storing another replaces it. `kleya creds remove agent` deletes it, and succeeds if there is none. Neither prints the token. On a Node, where the daemons use `/run/kleya`, `store` is refused (`2`), because the login would stay on the disk there.
>
> | System | Place |
> |---|---|
> | macOS | Keychain, service `dev.kleya.creds.agent`, account `operator` |
> | Linux | `~/.config/kleya/creds/agent.json` (`0600` in a `0700` directory) |
>
> The Keychain is reached through its API and never with the token as an argument of a program. The file on Linux is not encrypted, like the key file of a Space, so every program of the user can read it.
>
> `describe` returns `<NAME>:<fingerprint>` as the identity. The fingerprint is the first 16 hexadecimal digits of the BLAKE3 digest of the token, so that the operator can tell two tokens apart. The issuer offers no way to ask whose token it is, so `verified` means only that the operator stored it on this machine.
>
> **Expiry.** The issuer does not say when such a token ends, and Kleya does not claim to know. `expires` is the time at which Kleya wipes its copy: `AGENT_DELIVERY_HOURS` (24) after `issue`, or what `kleya space creds sync --ttl-hours` says, from 1 to `AGENT_DELIVERY_HOURS_MAX` (168). For presets whose source has an expiry, `--ttl-hours` can only shorten it. A value outside the range is a usage error (`2`). This source is the one exception from the rule that an expiry must come from the issuer. The consent question therefore says what a Node can do with the token:
>
> ```text
> Send CLAUDE_CODE_OAUTH_TOKEN (3f2a91c04b1d7e55) to node 'dev'? Programs there can read it, and it works until its issuer ends it [y/N]
> ```
>
> **Where the token may go.** Only into the memory of one host for each consent: to one program, or to the `kleya-spaced` of the host that `kleya space creds sync` or `kleya launch` names. The operator gives the consent at the terminal, or in advance with a [blanket approval](../11-credentials-and-sso.md). `--persist-s3` with this source is refused (`2`) before anything is asked or sent. Every member of a Space can read `grants/current.sealed`, also a Node with access to a single workspace, and whoever has read it can use the token until the issuer ends it. If a host that had the token is lost or no longer trusted, `kleya node revoke` and `kleya space revoke` are not enough: the operator ends the token at its issuer. Both commands print that sentence if a login is stored on this machine.
>
> ## Blanket approval
>
> `kleya creds approve agent` allows Kleya to send the stored login to new Nodes without a question, for a limited time and a limited number of Nodes. An agent or script on the operator's machine can then replace a Node with nobody at the terminal.
>
> ```text
> kleya creds approve agent [--hours HOURS] [--nodes COUNT]
> kleya creds approve agent --end
> kleya creds status agent [--json]
> ```
>
> | Limit | Value | Meaning |
> |---|---|---|
> | `AGENT_APPROVAL_HOURS` | 12 | Time without `--hours` |
> | `AGENT_APPROVAL_HOURS_MAX` | 168 | Longest time. The shortest is 1 hour |
> | `AGENT_APPROVAL_NODES` | 20 | Nodes without `--nodes` |
> | `AGENT_APPROVAL_NODES_MAX` | 100 | Most Nodes. The fewest is 1 |
> | `AGENT_APPROVAL_PROMPT_SECONDS` | 60 | Wait for the answer |
> | `AGENT_APPROVAL_CLOCK_BACK_SECONDS` | 300 | How far the clock may go back without ending the use |
> | `AGENT_DELIVERY_RECORDS_MAX` | 1,000 | Entries in the record of deliveries |
>
> **Giving it.** The command names what it allows and asks. The answer defaults to no:
>
> ```text
> Programs on these Nodes can read the token. It works until its issuer ends it, also after this approval.
> Send CLAUDE_CODE_OAUTH_TOKEN (3f2a91c04b1d7e55) without asking to up to 20 Nodes that this machine has launched or launches until 2026-12-27 06:30 UTC? [y/N] (60 s, then no)
> ```
>
> stdin and stderr must both be terminals, and what was typed before the question does not count. There is no `--yes`, no variable and no configuration key that gives an approval. There is one approval, and a new one replaces it: the time and the number of Nodes begin again. `--end` ends it at once. It asks nothing, needs no terminal, and succeeds if there is none.
>
> **What it covers.** A delivery goes without a question if all of this is true:
>
> - It carries the stored login, with the same variable and fingerprint as at the approval. Storing another login or removing it ends the approval. A login from a plugin or binding, every other preset and the keys of MCP servers are not covered.
> - The Node was launched by this machine: it has a `paired` `HostBinding` here whose provider is not `manual`. It does not matter whether the launch was before or after the approval. A machine that was enrolled by hand is not covered, and neither is a revoked Node or this machine itself.
> - The Node has had the login under this approval already, or the number of Nodes is not used up.
> - The copy on the Node ends after at most `AGENT_DELIVERY_HOURS` (24). A longer `--ttl-hours` needs a person.
> - The approval has not ended.
>
> **What it changes.** These commands then send the login without asking, on a terminal too. Nothing is sent unless one of them names the preset:
>
> | Command | Who gets the login |
> |---|---|
> | `kleya launch --space SPACE --preset agent` | `kleya-spaced` of the new Node, for programs in that Space |
> | `kleya space creds sync SPACE --preset agent --node HANDLE` | The same on a Node that runs |
> | `kleya node harness HANDLE --preset agent -- PROGRAM` | One program |
>
> If a command names other presets too, those still ask.
>
> **What the operator sees.** Each delivery writes a line to stderr before it is sent:
>
> ```text
> sending CLAUDE_CODE_OAUTH_TOKEN (3f2a91c04b1d7e55) to node 'dev-2' without asking: approved until 2026-12-27 06:30 UTC, 3 of 20 Nodes
> ```
>
> Kleya also records every delivery of the stored login to a Node, with an approval or a question, before it is sent. What cannot be recorded is not sent (`74`). A delivery that fails later stays in the record, because the Node may have got the token. `kleya creds status agent` prints the stored login, the approval with its end and the Nodes used, and one line for each Node: name, ID, fingerprint, first and last delivery, how many went without a question, and when the last copy ends, or `-` if only single programs got it. `--json` prints the same as an `AgentLoginStatus` in a `data` envelope. The three commands above have no `--json`, and their stdout does not change. The record outlives the approval and the Node, and keeps the Nodes with the latest deliveries.
>
> **Three different ends.** `kleya creds approve agent --end` prints the second and third row with the Nodes that they concern:
>
> | What ends | When | What it means |
> |---|---|---|
> | The approval | After its hours, with `--end`, or when the stored login changes | Kleya asks again before it sends the login to any Node. Nodes that have it keep it |
> | The copy on a Node | At most 24 hours after a delivery under an approval, otherwise after `--ttl-hours`, or with `kleya space creds revoke SPACE --node HANDLE` | New programs there do not get the login. Programs that have it keep it for as long as they run |
> | The token itself | When its issuer ends it, which the operator can ask for there | It works nowhere any more. Nothing else helps if a Node that had it is not trusted. Revoking the Node or ending the approval does not do this |
>
> **Time.** The end is a time of day on the operator's machine, so an approval also ends while the machine sleeps. Kleya notes the time at each use. If the clock then shows a time more than `AGENT_APPROVAL_CLOCK_BACK_SECONDS` before the last one noted, the approval is not used. A clock that is set back to a time after that is not noticed, and the approval lasts longer by as much. The end is checked immediately before sending. A delivery that passed is completed; it is a matter of seconds. `kleya launch` checks at the start, so that it does not launch in vain, and again before it sends.
>
> **Storage.** `~/.config/kleya/creds/agent-approval.json` holds the approval and `agent-deliveries.json` the record, on macOS too. Neither holds the token. Both are regular files of the user with mode `0600` in a `0700` directory. They are replaced atomically, under an exclusive lock on `creds/lock` from the check to the record, so that two commands cannot take the last place both. A file that is a symbolic link, belongs to somebody else, has another mode, is not valid or allows more than the limits is not used: the command exits `2` and names the file. `--end` deletes the file of the approval without reading it.
>
> **What this protects against.** The approval sets bounds for a program that makes mistakes: one that launches Nodes in a loop, goes on for days, or names a machine that the operator enrolled by hand. A Node cannot use, see or extend an approval, and neither can another user of the machine. It does not stop a program of the same user on the operator's machine that sets out to get the token. Such a program can write the approval itself, delete the record, or answer the question through a terminal that it opens. On Linux it can read the login directly. Kleya does not sign the files, because the same program could use the key. This also applies to an agent that runs there. And whoever has the token on a Node can pass it on.
>
> **Without a terminal.** If no approval covers a delivery, a command on a terminal says why and asks. Otherwise nothing is sent, and stderr has the reason and the command that helps:
>
> ```text
> CLAUDE_CODE_OAUTH_TOKEN (3f2a91c04b1d7e55) was not sent to node 'dev-2': the approval ended at 2026-12-27 06:30 UTC. The operator can give a new one at a terminal: kleya creds approve agent
> ```
>
> | Situation | Exit |
> |---|---|
> | No approval, or it has ended, is for another login, has no Node left, does not cover this Node or `--ttl-hours`, or the clock was set back | `10` |
> | `approve` without a terminal, declined, interrupted or not answered in time | `10` |
> | `approve` on a Node, without a stored login, or while a plugin or binding supplies `agent`; `--hours` or `--nodes` outside its range or with `--end` | `2` |
> | A file that is not used, as described under Storage | `2` |
> | The delivery or the approval cannot be recorded | `74` |
>
> ## Credentials for one program
>
> `kleya node harness HANDLE --preset PRESET` authorizes the presets like `kleya space creds sync` and delivers the `SessionPacket` to `kleya-noded` for this one program:
>
> 1. `kleya` checks that the Node is ready, asks for consent unless a blanket approval covers the delivery, and gets the values.
> 2. It sends `run-credentials` with an identifier of 32 random bytes in `CoreFrame::CapabilityControl` over `kleya/core/1`, after its post-quantum handshake.
> 3. The `Run` request names the identifier. `kleya-noded` puts the values into the environment of the program and forgets them. A `Run` with an identifier that it does not hold starts nothing and ends with the reason `credentials of this run are gone`; `kleya` exits `74`.
>
> `kleya-noded` never writes the values to a file or log. It wipes a packet that no `Run` has named within `RUN_CREDENTIALS_SECONDS` (60), and holds at most `RUN_CREDENTIALS_MAX` (16). A packet of a run is at most `RUN_CREDENTIALS_BYTES_MAX` (32,768) bytes, less than the 48 KiB of others, because it has to fit one IPC frame after base64. A packet that is too many, too large, expired or under an identifier in use is refused. The program and everything that it starts can read the values for as long as they run. So can every other process of the same user on the Node. Kleya cannot take them back, and `kleya node revoke` does not either.
>
> For programs that start without a person at the terminal, `kleya space creds sync <space> --preset agent --node <handle>` asks once, or not at all under a blanket approval. Programs in `kleya space exec` on that Node then get the login until the packet expires.

### `.specs/11-credentials-and-sso.md` → Browser-based login (Modify)

Current text:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code.

Becomes:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. The one token that it keeps is the [stored login of a coding agent](../11-credentials-and-sso.md), which the operator pastes and Kleya neither obtains nor renews.

### `.specs/11-credentials-and-sso.md` → Assumptions and open questions (Modify)

In the decision *Credential ownership*, current text:

> **Enable native session consumption only.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping.

Becomes:

> **Enable native session consumption only, with one exception.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping. The exception is the stored login of a coding agent, because subscriptions offer no session that a tool could hand over.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the last paragraph, current text:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons)

Becomes:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced`, or to `kleya-noded` for one program,

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the table of presets, current text:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` or `OPENAI_API_KEY` |

Becomes:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` or `OPENAI_API_KEY` |

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Pipe and PTY rules (Add)

A new section after this one:

> ## Environment of programs
>
> A program starts with these variables and no others from the daemon. Later rows replace earlier ones:
>
> | Source | Variables |
> |---|---|
> | `kleya-noded` | `HOME`, `USER`, `LANG`, `PATH`, `TERM` with a PTY, and `KLEYA_RUNTIME_DIR` with the runtime directory of the daemon, so that `kleya` on the Node reaches the same daemons |
> | `RemoteMachine.env`, then `RemoteJob.env` | As configured |
> | Credentials of the run | Those of `--preset`. If they have a variable of the `agent` preset, the other variables of that preset are removed, so that a program never has two logins |
>
> If a program is not found, the reason names it and the `PATH`: `program 'codex' not found in /home/ec2-user/.local/bin:…`.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Add)

A new section "Control socket" after this one. Library adds a section of the same name. Whichever is merged second adds its requests to the text and the types of the first:

> ## Control socket
>
> `<run>/caps/nodes/default.sock` accepts one `NodeControlRequest` for each connection and answers with a `NodeControlReply`. The paired controller reaches it with `CoreFrame::CapabilityControl` over `kleya/core/1`. `health` returns the revision. A request that is not valid gets `invalid`, whose reason quotes nothing from the request. No request returns a value that was stored.
>
> `run-credentials` stores a `SessionPacket` under an identifier for one later `Run`, as described in [Credentials for one program](../11-credentials-and-sso.md). Processes of the same user on the Node can reach the control socket too. They can add a packet, and so fill all places until those are wiped, but not read or replace one.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, Codex, and optionally `xterm-ghostty` terminfo via `tic`. It sets `hasCompletedOnboarding` in `~/.claude.json` and keeps the other fields, which the installer of Claude Code may have written, because Claude Code otherwise shows its login screen even if the environment has a token. If the installer of Codex or this setting fails, the bootstrap goes on and writes a warning to its log. Another harness is installed by a `RemoteJob` into `~/.local/bin`, which is on the `PATH` of programs.

### `.specs/spaces/specs/02-namespace-and-vcs.md` → Unattended commit signing (`git` and `jj`) (Modify)

In the bullet on `kleya space exec`, current text:

> `gpg.ssh.program` invoking `kleya space sign-commit`, `gpg.ssh.allowedSignersFile` pointing to `repo/.git/kleya-space/allowed_signers`) and `jj` (`signing.behavior = "own"`, `signing.backend = "ssh"`, `signing.key = "ssh-ed25519 <pub>"`, `signing.backends.ssh.program` invoking `kleya space sign-commit`, `signing.backends.ssh.allowed-signers` pointing to `repo/.git/kleya-space/allowed_signers`) through environment variables without writing private keys into the mount.

Becomes:

> `gpg.ssh.program` with the path of the running `kleya`, `gpg.ssh.allowedSignersFile` pointing to `repo/.git/kleya-space/allowed_signers`) through environment variables without writing private keys into the mount. It does not configure `jj`, whose commits are unsigned unless the user has set up signing.

And after that bullet:

> - **The signing program.** Git accepts one executable there, without arguments, and calls it like `ssh-keygen`. `kleya` therefore treats a first argument `-Y` as `kleya space sign-commit -Y`. `kleya space exec` names its own executable in `exec-env`, as an absolute path without symbolic links, so no further file has to be installed. `sign-commit` accepts every option that Git passes: `-U` (the key is in an agent), which it ignores for `sign`, and `-O` and `-r` (options and revocation file for verifying), which it passes to `ssh-keygen` for the other operations. An option that it does not know is refused, so that a signature is never checked less strictly than Git asked for. Space and workspace come from `KLEYA_SPACE` and `KLEYA_SPACE_WS`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Modify)

In the bullet **Consumption**, current text:

> injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, and wires `kleya space sign-commit` (`KLEYA_SPACE`, `KLEYA_WORKSPACE`, `GIT_CONFIG_*`, `JJ_CONFIG`) for `git` and `jj` when `commit_signing` is enabled

Becomes:

> injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, and wires the [signing program](../spaces/specs/02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj) (`KLEYA_SPACE`, `KLEYA_SPACE_WS`, `GIT_CONFIG_*`) for `git` when `commit_signing` is enabled

In the bullet **Git push, fetch, and unattended commit signing**, current text:

> while signing `git` and `jj` commits locally

Becomes:

> while signing `git` commits locally

And as a new bullet:

> - **Author.** Each of name and email comes from the `git` preset if that was synced, or else from `SpaceConfig.author_template`, or else is `kleya-space-<ws>` and `<ws>@<space>.kleya.invalid`. In the last case `kleya space exec` says on stderr that commits get an invented author, and how to change that. `JJ_USER` and `JJ_EMAIL` have the values of the author.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Modify)

In the bullet **Issuance**, current text:

> delivers it to local or paired-Node `kleya-spaced` for broadcast over `kleya/space/1`, and optionally writes `grants/current.sealed` to S3 when `--persist-s3` is passed.

Becomes:

> and delivers it to the local or paired-Node `kleya-spaced`. Without `--persist-s3` the packet stays in the memory of that host. With it, `kleya-spaced` also writes `grants/current.sealed` to S3 and announces its digest over `kleya/space/1`.

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Space-attached credentials and identities (Add)

> - **Hosts that come later.** With `--persist-s3` the packet is for every host of the Space until it expires, also for those that attach later. `kleya-spaced` reads `grants/current.sealed` when it attaches, when a peer announces credentials, and with each poll if its ETag has changed. It uses the packet only if all of this is true:
>
>   - The signature of the root key is valid.
>   - It is sealed under the current key generation. `kleya space revoke` and `rotate-keys` begin a new one, so they end the use of every packet from before.
>   - It has not expired, and this host has not been told to revoke it.
>   - It is newer than the last packet that this host read from the bucket.
>   - The host has no unexpired packet that was sent to it directly. That one is used alone, and presets are not mixed.
>
>   A missing or unreadable object changes nothing. `kleya space creds revoke` deletes the object and tells the peers, and exits `74` if the object could not be deleted.
> - **Who can read a persisted packet.** Every member, also one whose grant covers a single workspace, so the consent question says `every host of space 'work', also later ones` in place of the Node. A member keeps what it has read. One with write access to the bucket can also put a deleted packet back, which hosts that attach or restart after that use until it expires or the keys are rotated. For this reason a [stored login](../11-credentials-and-sso.md) is never persisted.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Three lines of the command block change. Current text:

> ```text
> kleya space creds sync <name> --preset <preset>... [--persist-s3] [--node <handle>]
> ```

Becomes:

> ```text
> kleya space creds sync <name> --preset <preset>... [--ttl-hours <hours>] [--persist-s3] [--node <handle>]
> ```

Current text:

> ```text
> kleya space exec --ws <ws> <name> -- <program> [arg...]
> ```

Becomes:

> ```text
> kleya space exec --ws <ws> [--no-watch] <name> [-- <program> [arg...]]
> ```

Current text:

> ```text
>                    [--mountpoint <path>] [--lease-mode strict|optimistic]
> ```

Becomes:

> ```text
>                    [--mountpoint <path> | --no-mount] [--lease-mode strict|optimistic]
> ```

In the paragraph **`exec`**, current text:

> A program started by `kleya node harness` is not watched in this way. It gets read-only errors from the mount.

Becomes:

> With `--no-watch`, `exec` does not ask about the workspace after the start, and the program gets read-only errors from the mount. `kleya node harness --space` and `kleya launch --space --connect` start their program with it, so that a short loss of the network does not end a session.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the first sentence of the paragraph **`exec`**:

> The program starts in `ws/<ws>` of the mount, or in the current directory if that is inside this workspace. If the Space is not mounted, `exec` starts nothing and exits `2` with the command that mounts it. Without a program it starts the login shell of the user. Variables of the synced packet replace those of the caller, and if it has one of the `agent` preset, the others of that preset are removed, so that a program never has two logins.
>
> `kleya node harness --space --preset PRESET` passes the hidden option `--own-preset PRESET` to `exec` on the Node. For each preset named so, `exec` keeps the variables of its own environment and leaves out those of the packet. For `git` that includes the author. An operator who names a preset for one program so gets it whatever the Space has.

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> 5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Becomes:

> 5. With `--preset agent`, sends the [stored login](../11-credentials-and-sso.md) to `kleya-spaced` on the Node, as `kleya space creds sync --node` does. Then applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly. The shell or harness is an ordinary `kleya/node/1` run of `kleya space exec --ws <ws> --no-watch <space> -- <program>` on the Node, with `kleya` from the `PATH` of programs, so it has the credentials and author of the Space. `kleya node harness --space` does the same. Neither `kleya-noded` nor its protocol knows about Spaces. `RemoteJob` runs outside of the workspace, as before.

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Add)

> `--preset agent` needs `--space` and accepts no other preset. The login is checked before the provider is contacted: if there is none, the command exits `2`, and if no [blanket approval](../11-credentials-and-sso.md) covers it, `kleya` asks, naming the new Node, or exits `10` without a terminal. Nothing has been launched by then. The answer is for this launch only. The login is sent after the Space is attached and before machine settings and jobs, so that a job can start an agent in the Space.
>
> If an approval has ended or has no Node left by then, `kleya` does not send the login, leaves out the steps after it and exits `10`. The Node keeps running with the Space attached, and stderr names the `kleya space creds sync` command that goes on. With `--dry-run` nothing is asked or sent, and the approval is not used.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> | 10 | `UserAborted` | Confirmation or interactive consent declined, or not given in time |

Becomes:

> | 10 | `UserAborted` | Confirmation or interactive consent declined, not given in time, or needed where nobody can be asked and no [blanket approval](../11-credentials-and-sso.md) covers it |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `kleya space init`:

> Without `--author-name` and `--author-email`, `init` takes `user.name` and `user.email` from the global Git settings of the user as `author_template`, if both exist. stdout ends with `commits are made as 'Name <email>'`, or with `no author: commits get an invented one` and the two options. `{workspace}` in either is replaced only if it was given as an option.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After "Default lease mode":

> **Mountpoint on a Node.** `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` mount the Space where it was mounted there before, or else at `~/space/<name>` of the Node's user, which `kleya-spaced` resolves. `--mountpoint <PATH>` of `kleya space attach` replaces that. `kleya space attach --no-mount` attaches the Space without a mount, for a Node that may not mount or that only serves chunks to others. A Space that is mounted already stays where it is, and `--mountpoint` with another path or `--no-mount` is then refused (`2`). If the directory exists and is not empty, nothing is mounted and the command fails.

### `.specs/02-cli-surface.md` → Subcommands (Add)

`kleya creds <store|remove|approve|status> agent` becomes a line of the list after `kleya space`, `[--preset agent]` is added to `kleya launch` after `[--site LABEL]`, and this follows the list:

> ```text
> kleya creds store agent [--variable NAME]
> kleya creds remove agent
> kleya creds approve agent [--hours HOURS] [--nodes COUNT] | --end
> kleya creds status agent [--json]
> kleya launch --space SPACE --preset agent ...
> kleya node harness HANDLE [--preset PRESET]... [--pty] [--space SPACE ...] -- ARGV...
> kleya space attach NAME --node HANDLE [--mountpoint PATH | --no-mount] ...
> kleya space creds sync NAME --preset PRESET... [--ttl-hours HOURS] [--persist-s3] [--node HANDLE]
> kleya space exec NAME --ws WS [--no-watch] [-- COMMAND...]
> ```
>
> `--preset` needs a terminal for the consent, unless a [blanket approval](../11-credentials-and-sso.md) covers the login. Without a stored login or another source for `agent` it exits `2` and prints both commands that make one. A refused consent is `10`, and nothing is started.

### `.specs/02-cli-surface.md` → Output conventions (Add)

After the bullet on confirmation prompts:

> - `kleya creds approve agent` asks like the second question of `terminate`: only when stdin and stderr are both terminals, with a time limit, and without input typed before. No option answers it. The approval that it stores replaces later questions, and only those about the stored login.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

A row after "Self-update":

> | **Stored logins** | `kleya creds store\|remove\|approve\|status agent` | No | None |

---

## Type changes

The global schema does not change: `SessionSource.provider` stays as it is, because `operator-token` cannot be bound.

[`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) gets these definitions. The variant `run` of `NodeRequest` gets the optional property `credentials`, a `RunCredentialsId`. `health` keeps the fields of today's reply and gets `kind`:

```json
{
  "$defs": {
    "RunCredentialsId": {
      "type": "string",
      "pattern": "^[0-9a-f]{64}$",
      "description": "Names a packet that was stored with run-credentials."
    },
    "NodeControlRequest": {
      "description": "JSON payload of CoreFrame::CapabilityControl for the capability nodes. The packet is at most RUN_CREDENTIALS_BYTES_MAX bytes.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "health" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "id", "packet"],
          "properties": {
            "kind": { "const": "run-credentials" },
            "id": { "$ref": "#/$defs/RunCredentialsId" },
            "packet": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket" }
          }
        }
      ]
    },
    "NodeControlReply": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "instance", "revision", "status"],
          "properties": {
            "kind": { "const": "health" },
            "capability": { "const": "nodes" },
            "instance": { "const": "default" },
            "revision": { "type": "string" },
            "status": { "const": "ok" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "ok" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "reason"],
          "properties": {
            "kind": { "const": "invalid" },
            "reason": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/RemoteReason" }
          }
        }
      ]
    }
  }
}
```

In [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), the variant `attach-grant` of `SpaceIpcRequest` gets the optional property `headless`. `true` together with a `mountpoint` is answered with `invalid`. These two variants are replaced, the first in `SpaceIpcRequest` and the second in `SpaceIpcResponse`. `mountpoint` is absent if the Space is not mounted:

```json
[
  {
    "type": "object",
    "additionalProperties": false,
    "required": ["ipc_version", "kind", "workspace", "sign_program"],
    "properties": {
      "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
      "kind": { "const": "exec-env" },
      "workspace": { "$ref": "#/$defs/WorkspaceName" },
      "sign_program": { "type": "string", "pattern": "^/", "maxLength": 4096 }
    }
  },
  {
    "type": "object",
    "additionalProperties": false,
    "required": ["kind", "env"],
    "properties": {
      "kind": { "const": "exec-env" },
      "env": { "type": "object", "additionalProperties": { "type": "string" } },
      "mountpoint": { "type": "string", "pattern": "^/", "maxLength": 4096 }
    }
  }
]
```

[`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) gets these definitions. `AgentApproval` and `AgentDeliveries` are the two files, and `AgentLoginStatus` is the output of `kleya creds status agent --json`. All times are Unix seconds. A file is refused if `expires` is not 1 to 168 hours after `given`, `last_used` is before `given`, or `nodes` has more entries than `nodes_max`:

```json
{
  "$defs": {
    "AgentLoginIdentity": {
      "type": "string",
      "pattern": "^(ANTHROPIC_API_KEY|CLAUDE_CODE_OAUTH_TOKEN|CODEX_API_KEY|OPENAI_API_KEY):[0-9a-f]{16}$",
      "description": "Variable and fingerprint of a stored login."
    },
    "AgentApproval": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "identity", "given", "expires", "last_used", "nodes_max", "nodes"],
      "properties": {
        "version": { "const": "1" },
        "identity": { "$ref": "#/$defs/AgentLoginIdentity" },
        "given": { "type": "integer", "minimum": 0 },
        "expires": { "type": "integer", "minimum": 0 },
        "last_used": { "type": "integer", "minimum": 0, "description": "Equal to given until the first use." },
        "nodes_max": { "type": "integer", "minimum": 1, "maximum": 100 },
        "nodes": {
          "type": "array",
          "maxItems": 100,
          "uniqueItems": true,
          "items": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
        }
      }
    },
    "AgentDelivery": {
      "type": "object",
      "description": "Deliveries of one stored login to one Node.",
      "additionalProperties": false,
      "required": ["handle", "host_id", "node_endpoint", "identity", "first", "last", "count", "without_question", "copy_ends"],
      "properties": {
        "handle": { "type": "string", "minLength": 1, "maxLength": 256, "description": "Name that the last command used." },
        "host_id": { "type": "string", "minLength": 1 },
        "node_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "identity": { "$ref": "#/$defs/AgentLoginIdentity" },
        "first": { "type": "integer", "minimum": 0 },
        "last": { "type": "integer", "minimum": 0 },
        "count": { "type": "integer", "minimum": 1 },
        "without_question": { "type": "integer", "minimum": 0 },
        "copy_ends": {
          "type": ["integer", "null"],
          "minimum": 0,
          "description": "Latest end of a copy in kleya-spaced. Null if only single programs got the login."
        }
      }
    },
    "AgentDeliveries": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "deliveries"],
      "properties": {
        "version": { "const": "1" },
        "deliveries": { "type": "array", "maxItems": 1000, "items": { "$ref": "#/$defs/AgentDelivery" } }
      }
    },
    "AgentLoginStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["login", "approval", "deliveries"],
      "properties": {
        "login": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/AgentLoginIdentity" }] },
        "approval": {
          "anyOf": [
            { "type": "null" },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["identity", "given", "expires", "nodes_max", "nodes_used", "in_force", "reason"],
              "properties": {
                "identity": { "$ref": "#/$defs/AgentLoginIdentity" },
                "given": { "type": "integer", "minimum": 0 },
                "expires": { "type": "integer", "minimum": 0 },
                "nodes_max": { "type": "integer", "minimum": 1, "maximum": 100 },
                "nodes_used": { "type": "integer", "minimum": 0, "maximum": 100 },
                "in_force": { "type": "boolean", "description": "False if it has ended, is for another login or the clock was set back." },
                "reason": { "type": ["string", "null"], "minLength": 1, "description": "Why it is not in force; null if it is." }
              }
            }
          ]
        },
        "deliveries": { "type": "array", "maxItems": 1000, "items": { "$ref": "#/$defs/AgentDelivery" } }
      }
    }
  }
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

So that an agent on the own machine can replace a reclaimed spot Node alone, the operator allows it before leaving:

```bash
kleya creds approve agent                  # asks once, for 12 hours and 20 Nodes
```

The agent then needs nobody at the terminal:

```bash
kleya launch --name dev-2 --space work --ws agent-1 --preset agent
kleya node harness dev-2 --space work --ws agent-1 -- claude -p "…"
```

Later the operator looks at which Nodes got the login, and ends the approval early if the work is done:

```bash
kleya creds status agent
kleya creds approve agent --end
```

Without an approval, the same `kleya launch` asks at the terminal before it launches.

Credentials that end by themselves, such as an AWS session, reach every Node of the Space through the bucket:

```bash
kleya space creds sync work --preset aws --persist-s3
```

A Node that was sent a packet directly uses that one alone. An agent that needs both gets the login for its program instead, so the launch goes without `--preset`:

```bash
kleya launch --name dev-2 --space work --ws agent-1
kleya node harness dev-2 --preset agent --space work --ws agent-1 -- claude -p "…"
```

### Pull requests

Each is independent unless it says otherwise.

1. **Find the daemon.** `Settings::resolve` in `crates/node-daemon/src/process.rs` gets the runtime directory of the session context. `space/status.rs` calls `spaces_state_dir(false)`; it takes the Node's directory if the runtime directory is `/run/kleya`.
2. **Sign commits.** The rewrite of a first argument `-Y` in `main.rs`, the three options, the variable, and `sign_program` in `exec-env`. `--sign-program` of `kleya-spaced`, `DEFAULT_SIGN_PROGRAM` and `KLEYA_WORKSPACE` are removed.
3. **Author.** `space init` and `handle_exec_env`.
4. **Enter the workspace.** After 1. `AttachOptions::to_enter` and the resolution in `finish_attach` of `service/attach.rs`; the start directory, `--no-watch` and login shell in `space/exec.rs`, for which `exec-env` returns the mountpoint; and the two callers in `node.rs`, `run_node_shell` and `run_node_exec`.
5. **Harnesses on Nodes.** The template, its snapshots and the message for a missing program. Codex is installed with `curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh`. The template runs with `set -e` and `pipefail`, so this step is wrapped to end in a warning. The installer checks SHA-256 digests that it downloads itself, so the trust is in the site, as with Claude Code. The test of the space left in the user data stays green.
6. **Stored login.** `kleya creds`, the source `operator-token`, and with it `kleya space creds sync --preset agent`.
7. **Credentials for later hosts.** Reading `grants/current.sealed` in `space-daemon`, and `--ttl-hours`. The digest in `AnnounceCredentials` tells a peer whether the object that it reads is the announced one. `handle_revoke_creds` ignores the error of the deletion now and returns it instead.
8. **`--preset` on `node harness`.** After 6. Uses `NodeControlRequest`, which Library adds as well; the first of the two to be merged brings it. `handle_local_control` in `crates/node-daemon/src/bus.rs` ignores its payload today. `--own-preset` belongs to this pull request. A compile-time assertion ties `RUN_CREDENTIALS_BYTES_MAX` to `IPC_FRAME_BYTES_MAX`.
9. **Blanket approval.** After 6 and 8. `approve` and `status`, and `--preset agent` on `kleya launch`.
   - The check is one function in `crates/kleya-cli/src/session/`. It gets the binding, the time and the hours of the copy, and returns either the approval or the reason why not. `authorize_presets` in `session.rs` knows only a text for its target and asks through a callback, so it gets the binding of the Node and leaves the question out if the approval covers `operator-token`.
   - The check that counts, with the record, runs after `owner.current` in `run_space_creds`, because that can take long.
   - The question uses `ask_within` in `dispatch.rs`; the files use `read_private_secret_file` and `write_private_atomic` in `bindings.rs`.
   - Pull request 6 records nothing yet. The record of deliveries begins here, also for those with a question.
   - The limits are in `limits.rs` of `kleya-core`, with compile-time assertions that each default is within its maximum and that `AGENT_DELIVERY_RECORDS_MAX` is at least `AGENT_APPROVAL_NODES_MAX`.
   - `skills/using-kleya/SKILL.md` says that an agent which gets `10` here asks its operator, and never answers the question or writes the files itself.

### Tests

- Commit signing end to end with real Git in `kleya space exec` against a loopback daemon: `git commit`, `git verify-commit` and `kleya space verify-commit`. The present tests call the shim directly and so missed all three faults.
- A program started by a loopback `kleya-noded` runs `kleya cap list` and sees the capabilities as running.
- Author: each source, a `git` preset with only one of the two fields, and the hint.
- Attach: default mountpoint, earlier mountpoint, `--no-mount`, and a Space that is already mounted.
- `exec`: from the home directory, from inside the workspace, from another workspace, without a mount and without a program. `node harness --space` against loopback daemons prints the workspace as its directory and has the synced variables.
- Persisted credentials with two hosts: one that attaches later gets them; an expired packet, one with a wrong signature, an older one, one of an earlier key generation and a revoked one are ignored; one that was sent directly is kept; after `creds revoke` neither host has them, and a failed deletion is `74`.
- A stored login with `--persist-s3` is refused, alone and beside another preset, and the object store sees no request.
- `node revoke` and `space revoke` say that the token has to be ended at its issuer if a login is stored, and nothing if none is.
- `--ttl-hours` 0, 1, 168 and 169, and one longer than the expiry of the source.
- `node harness --space --preset`: the program has the login of the run and not that of the Space, for `agent` and `git`, and never two variables of `agent`.
- Bootstrap: an existing `~/.claude.json` keeps its fields, and a Codex installer that fails leaves a ready Node.
- `creds store`: a token of 0, 1, 8,192 and 8,193 characters, with a space and with a line feed; stdin and terminal; mode of the file; replacing and removing; refusal on a Node.
- Credentials of a run: used once; a second `Run` with the same identifier fails; wiped after 60 seconds with a paused clock; 16 and 17 packets; packets of 32,767, 32,768 and 32,769 bytes; an identifier in use; no request returns a value. A marker value is searched in the state directory, the logs and all output.
- Blanket approval, with a paused clock and a pseudo terminal:
  - `--hours` 0, 1, 168 and 169, `--nodes` 0, 1, 100 and 101, the defaults, and either with `--end`.
  - Giving: yes, no, an empty line, no answer for 60 seconds, input typed before the question, stdin or stderr not a terminal, no login, a plugin or binding for `agent`, and on a Node. `--help` of `approve` has no option that answers, and no variable or configuration key does.
  - Covered: each of the three commands sends without a question, with and without a terminal, and writes the line and the record. A second delivery to the same Node uses no further place.
  - Not covered, each with its reason and `10` without a terminal, and with a question on one: no approval, one second before, at and after the end, another token, the same token under another variable, a Node enrolled by hand, one Node more than allowed, `--ttl-hours` 24 and 25, another preset beside `agent`, and the own machine. A revoked Node is `2`.
  - Clock: 299, 300 and 301 seconds before the last use.
  - Files: link, other owner, mode `0644`, damaged, a time of 169 hours; `--end` works with each. A record that cannot be written sends nothing. 1,000 and 1,001 Nodes in the record.
  - Two commands at once for the last place: one of them sends.
  - `launch --preset`: no login, no approval and no terminal launch nothing; an approval that ends during the launch leaves the Node, sends nothing and runs no job; `--dry-run` uses no place; a job finds the login in `kleya space exec`.
  - `creds store` with another token and `creds remove` end the approval; the same token again does not. `status` in text and JSON against the schema. The marker value of the token is in neither file nor any output.
- `docs/e2e-aws.md` gets the four commands for a new Node as a manual step, with `claude -p` and `codex --version`.

---

## Merge plan

- **Order here:** 4 needs 1, 8 needs 6, and 9 needs both. The first five make agents usable with `kleya space creds sync` and a plugin.
- **Order of the five change specs from v0.1.0-rc.8.** They stay separate, because each can be built and merged alone. The most useful parts come first:
  1. The branch `fix/first-boot-readiness`, then [launch progress](2026-12-26-launch_progress.md) without the hint of `kleya list`.
  2. Pull requests 1 to 4 here: finding the daemon, signing, author, workspace.
  3. The profile and the quiet log of [Space commands](2026-12-26-space_command_output.md), and `import` and checkout with Git of [Repositories in a Space](2026-12-26-space_repository.md).
  4. Pull requests 5, 6, 8 and 9 here: harnesses, the stored login and its blanket approval.
  5. The rest: [macOS files](2026-12-26-macos_mount_files.md), `ws list`, checkout with `jj`, the hint of `kleya list`, and pull request 7 here. Each can wait or be dropped without harm to the others.
- **Existing Nodes** keep the `kleya` with which they were launched, because `kleya node update` replaces only the daemons. A Node from before pull request 4 refuses the new options of `exec` and has to be replaced.
- **The approval changes nothing on Nodes.** Its pull request concerns `kleya` alone, and works with a Node that has pull request 6 for `sync` and `launch`, and 8 for `harness`.
- **Existing Spaces:** an author can be added as `author_template` in `~/.config/kleya/spaces/<name>.json`, and reaches a Node with the next attach.
- **Other change specs:** Library, Cache and this one change step 5 of the orchestration page, the list of tools in the template or the paragraph **`exec`**. Whichever is merged later takes the merged text as its "Current text" and adds its own part. A branch `spec/space-without-mount` has no text yet; if it plans Nodes without a mount, `--no-mount` and `headless` are the names. Library refuses variables of the `agent` preset for MCP servers, so the two never set the same variable. [Repositories in a Space](2026-12-26-space_repository.md) needs pull request 1 to be used on a Node.

---

## Assumptions and open questions

**Assumptions**

- `claude setup-token` gives a token that is valid for one year, works with a subscription, and is read from `CLAUDE_CODE_OAUTH_TOKEN`, as the documentation of Claude Code says. It is not read with `--bare`.
- `hasCompletedOnboarding` is not documented. If a later version ignores it, the interactive program shows its login screen again, and `claude -p` still works.
- `codex exec` reads `CODEX_API_KEY`, as its [documentation](https://learn.chatgpt.com/docs/non-interactive-mode) says. The interactive Codex is not named there. It needs `codex login --device-auth` on the Node, which is in beta and stores a login in `~/.codex/auth.json` there.
- The installer of Codex puts the program into `~/.local/bin`. Pull request 5 checks this on a Node.

**Decisions**

- *How a program gets its login.* **For one program, from the operator's machine, in memory.** A login file on the Node would outlive the work and would be in every image or backup of the disk.
- *A token without a known expiry.* **Allowed for coding agents, with a clear question.** Subscriptions offer nothing shorter that works without a browser on the Node. Kleya limits how long it keeps its own copy and says that this does not end the token.
- *A signature for the stored login.* **None.** The signature protects against an item that somebody else put into a store. Here the operator pastes the token into `kleya`.
- *Channel for the values.* **`kleya/core/1`, not the `Run` request.** All secrets that Kleya sends to a Node take this way.
- *Credentials for later Nodes.* **The packet in the bucket, which exists already, and only for credentials that end by themselves.** It is sealed with keys that only members have and signed by the root key. The host that attaches a Node could also send its own copy, but then a Node would depend on that host being up.
- *A stored login in the bucket.* **Refused.** One Node with access to one workspace could read a token that is valid for up to a year, and neither revoking the Node nor deleting the packet would end it. New Nodes get the login from the operator's machine instead, with an answer at the terminal or a blanket approval.
- *A new Node without a person at the terminal.* **A blanket approval, given once at the terminal and with an end.** An orchestrating agent cannot answer a question, so replacing a spot Node would otherwise wait for a person. The approval stays on the operator's machine and allows that machine to send. Nothing that a Node or a member of a Space can read allows a delivery.
- *Which Nodes it covers.* **All that this machine launched, also before the approval, but none that was enrolled by hand.** With only later Nodes, an agent whose new Node is refused would still be refused after the operator gives the approval that the message asks for. A login also has to be renewed on a Node after 24 hours. A machine that was enrolled by hand is not replaced by an agent, and may have other users.
- *Default of 12 hours and 20 Nodes.* **One working day or one night, and room for many replacements.** The end of 168 hours is the longest time of a copy as well. The number stops a loop that launches Nodes, which a time alone does not.
- *Copies under an approval.* **At most 24 hours.** One day after the end of the approval, no `kleya-spaced` holds a copy any more that was sent without a question.
- *No limit to one Space.* **Left out.** Whoever can run `kleya` can attach any Space of the operator to a Node, so the limit would hold back little, and `node harness` needs no Space.
- *`--preset` at a launch.* **Only `agent`, and only with a Space.** The launch is the step that is repeated for a lost Node. Without a Space no daemon there would hold the login. Credentials that end by themselves reach a new Node through the bucket.
- *Name of the command that ends an approval.* **`approve agent --end`, not `revoke`.** `revoke` would sound as if the token ended.
- *Exit code.* **`10` for every missing approval.** It is the code of a consent that cannot be had, and the operator does the same in each case. The reason is on stderr.
- *Clock.* **The time of day, with a check for a clock that goes back.** A clock that counts from the start of the machine cannot be set back, but it begins again with each restart and is read differently on each system. Whoever can set the clock on purpose can mostly change the file too.
- *Watching a session.* **No, as today.** The mount refuses writes when the workspace is lost. An agent that is stopped at each loss of the network loses more than that protects.
- *Where `exec` starts.* **In the workspace, without an option.** The workspace is what `--ws` names. Whoever is in one of its directories stays there.
- *`kleya` in an SSH session on a Node.* **Not covered.** SSH is off by default, and `systemd` gives such a session an `XDG_RUNTIME_DIR` of its own. There `KLEYA_RUNTIME_DIR=/run/kleya` is needed, which `docs/troubleshooting.md` says.
- *Settings for harnesses.* **None.** Claude Code and Codex are installed like the other tools of the template.
- *Path of the signing program.* **The running `kleya`.** A wrapper script or link would be one more file to install, update and trust on each system.

**Open questions**

- *A blanket approval for an orchestrator that runs on a Node?* The login is not stored there, so such an agent cannot give it to further Nodes through Kleya, and needs `kleya` on the operator's machine for that. **Recommendation:** leave it so. The alternative is a Node that hands on a token which it cannot end.
- *More than one stored login, for Claude Code and Codex side by side?* The `agent` preset allows one variable. **Recommendation:** wait until somebody needs both on one Node. Then split `agent` into one preset for each harness, because sending both to every program gives each more than it needs.
- *Signatures of `jj` commits.* The canonical pages say that `exec` configures `jj` to sign through `JJ_CONFIG`. No code does, and this change removes the claim. **Recommendation:** a change of its own that first finds out how to add settings without replacing those of the user.
