# Change: Start an agent on a Node in one step

**Status:** Accepted · **Date:** 2026-12-26 · **Owner:** Kleya maintainers · **Target:** nodes, spaces, cli, credentials

`kleya creds store NAME` will keep secrets on the operator's machine, such as the login of a coding agent or a registry token. `--preset NAME` on every command that starts a program on a Node will hand them to that program as environment variables, in memory only. With `kleya creds approve NAME...` the operator will allow that in advance, for a limited time and for the Nodes that this machine launches, so that an agent can replace a reclaimed spot Node with nobody at the terminal. `kleya creds status` will list the Nodes that got a secret, and `required_presets` in the operator's configuration will name what a workspace always needs. Nodes will have Codex beside Claude Code, a Space will be mounted on a Node by default, and `kleya` on a Node will find its daemon. `kleya node harness --space` and `kleya launch --space --connect` will start in the workspace with everything that the Space provides, credentials that end by themselves will reach Nodes that are launched later, and commits there will be signed and have the operator as author.

---

## Motivation

Running a coding agent on a Node is a main use of Nodes. With v0.1.0-rc.8 none of the necessary steps worked without help:

- **The agent has no login.** `kleya node harness dev --pty -- claude` starts Claude Code with an empty environment and its login screen. `kleya space creds sync --preset agent` accepts only an item that its issuer has signed, or a plugin `kleya-auth-agent` that the user writes first. A subscription token from `claude setup-token` has no signature.
- **A token in the environment is not enough for the interactive program.** Claude Code 2.1.358 with `CLAUDE_CODE_OAUTH_TOKEN` and an empty home directory still asks for a theme and a login method. With `hasCompletedOnboarding` in `.claude.json` it goes on to the question whether the folder is trusted.
- **Programs need other secrets too.** `npm ci` with a private registry needs a token, and so do many tests and tools. No command that starts a program on a Node can give it one: `kleya node exec`, `node harness`, `node terminal`, `node apply`, `connect` and `launch` start it with the variables of the daemon and those of `RemoteMachine.env` and `RemoteJob.env`, which are documented as not secret. Only `kleya space exec` has credentials, those of fixed presets.
- **Codex is not installed**, although the documentation uses `codex exec` as an example. The failure says `program not found` without a name.
- **The Space is not there.** `kleya launch --space` and `kleya node harness --space` attach the Space and do not mount it, because the request has no mountpoint. The [orchestration page](../cli/specs/03-provisioning-and-orchestration.md) says that they mount `~/space/<space>`, and `docs/spaces.md` says that nothing is mounted without `--mountpoint`.
- **The program starts in the wrong place.** Both commands run it in the home directory with the plain environment of `kleya-noded`, without the credentials, the author and the watch over the lease that `kleya space exec` gives. `kleya space exec` itself starts the program in the current directory, not in the workspace.
- **Synced credentials reach one host only.** `kleya space creds sync --persist-s3` writes `grants/current.sealed`, and no code reads it to use it. A peer that gets `AnnounceCredentials` ignores it (`content.rs` in `crates/space-daemon/src`). So each new Node needs a person at a terminal, and a replacement for a reclaimed spot Node cannot start an agent. A login that the operator pastes must not go to the bucket at all, so it needs another way to do without that person.
- **`kleya` on a Node looks for the wrong daemon.** The daemons use `/run/kleya`. A program started by `kleya-noded` has neither `XDG_RUNTIME_DIR` nor `KLEYA_RUNTIME_DIR`, so `kleya` there looks in `~/.config/kleya/run`. `kleya cap list` shows everything as stopped, and `kleya space exec` fails with `io: No such file or directory`.
- **Commits in `kleya space exec` fail.** Three things are wrong at once. `gpg.ssh.program` is `kleya-space-sign-commit`, which no installation has. Git calls it with `-U`, which `kleya space sign-commit` refuses as an unknown option. And that command wants `KLEYA_WORKSPACE`, while the environment has `KLEYA_SPACE_WS`.
- **Commits have an invented author**, `kleya-space-<ws> <<ws>@<space>.kleya.invalid>`, unless `space init` was given both `--author-name` and `--author-email`. The `git` preset cannot correct this, because `handle_exec_env` writes the invented author over it.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Source `stored` and its exception from the expiry rule, secrets for programs, required presets, approval in advance, list of deliveries |
| [`01-domain-model.md`](../01-domain-model.md) | Add `SecretName` |
| [`03-configuration.md`](../03-configuration.md) | Add `required_presets` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | Secrets in the order of a launch |
| [`nodes/specs/02-machine-and-jobs.md`](../nodes/specs/02-machine-and-jobs.md) | Secrets of a job |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | Environment of programs, credentials of a run |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Control request `run-credentials` |
| [`05-bootstrap-rendering.md`](../05-bootstrap-rendering.md) | Codex, first start of Claude Code |
| [`spaces/specs/02-namespace-and-vcs.md`](../spaces/specs/02-namespace-and-vcs.md) | Signing program, no claim about `jj` |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | Author and environment of `exec`, credentials for all hosts |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | Default mountpoint, author at `init`, where `exec` starts |
| [`cli/specs/03-provisioning-and-orchestration.md`](../cli/specs/03-provisioning-and-orchestration.md) | How a shell or harness enters a workspace |
| [`07-error-model.md`](../07-error-model.md) | `10` if nobody can be asked and no approval covers the delivery |
| [`02-cli-surface.md`](../02-cli-surface.md) and [`cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) | `kleya creds`, `--preset`, `--no-mount`, `--ttl-hours` |
| [global](../canonical-types.schema.json), [`nodes`](../nodes/specs/canonical-types.schema.json), [`spaces`](../spaces/specs/canonical-types.schema.json) and [`cli`](../cli/specs/canonical-types.schema.json) schemas | Fold in [Type changes](#type-changes) |

User documentation: a section "Run a coding agent" in [`docs/getting-started.md`](../../docs/getting-started.md) with exactly the commands of [What the user does](#what-the-user-does); [`docs/credentials.md`](../../docs/credentials.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/configuration.md`](../../docs/configuration.md) (`required_presets`; `KLEYA_WORKSPACE` goes), [`docs/troubleshooting.md`](../../docs/troubleshooting.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its `evals/evals.json`.

*Library* (`2026-12-26-node_library.md` on the branch `spec/node-library`) covers skills, MCP servers and plugins. Keys of MCP servers are stored secrets of this document. Library adds how they reach the servers, and an approval that also fixes the servers.

**This change spec carries the way into a workspace.** *Cache* (`2026-12-26-spaces_cache.md` on the branch `spec/spaces-cache`) plans the same in its pull request 2, with an option `--chdir`. It is needed here first and does not depend on the cache. Cache drops that pull request and `--chdir`, and keeps the variables that it adds to `exec-env`. The option `--no-watch` has the same name and meaning in both, except that here a program is still not started in a workspace that is already lost.

---

## Proposed changes

Links in the quoted text resolve from this file and are adjusted at the merge.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Add)

A row in the table **Built-in sources**:

> | `stored` | agent, and every name that is not a preset | A secret that the operator has stored with `kleya creds store NAME`. It needs no binding and is used if neither a plugin nor a binding for the name exists |

And below that table:

> `op` and `macos-keychain` also serve every name that is not a preset, with the identity rules of `agent`. `windows-credential-manager` does not, because its signed helper knows only the presets. The plugin of such a name is `kleya-auth-<name>`. Their grants need an expiry, as for a preset.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the paragraph on dedicated items, current text:

> Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret.

Becomes:

> Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret. The source `stored` has rules of its own, described in "Stored secrets". It needs no attestation, and its values never go to a bucket.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Add)

Six new sections after this one:

> ## Stored secrets
>
> `kleya creds store NAME [--variable VARIABLE]` keeps a secret on the operator's machine, so that programs on Nodes can get it as an environment variable. It is meant for what works until its issuer ends it, such as the login of a coding agent, a registry token or the key of an MCP server. The command asks for the value on the terminal without showing it, or reads one line from stdin if that is not a terminal. A value is 1 to `SECRET_BYTES_MAX` printable ASCII characters without spaces. Storing a name again replaces its value and variable. `kleya creds remove NAME` deletes both, and succeeds if there is nothing. Neither command prints the value. On a Node, `store` is refused (`2`), because the secret would stay on the disk there. A Node is a machine whose runtime directory is `/run/kleya`, or on which `/run/kleya/kleyad.sock` exists, or is hidden from this user, while `KLEYA_RUNTIME_DIR` is not set.
>
> **Names.** A `SecretName` is 1–32 characters of `a-z`, `0-9` and `-`, and begins with a letter. The presets `aws`, `azure`, `cloudflare`, `gcp`, `git` and `github` have sources of their own and cannot be stored (`2`). A permanent token for such a service gets another name, for example `kleya creds store gh-bot --variable GH_TOKEN`. `agent` takes only a variable of its preset, and `CLAUDE_CODE_OAUTH_TOKEN` without `--variable`, the token that `claude setup-token` prints. Every other name needs `--variable`, and the error has a complete command as an example, with the name in upper case and `_TOKEN`: `kleya creds store npm --variable NPM_TOKEN`. No other name or prefix has a meaning.
>
> A name stands for one value in one variable, from whichever source. A service that needs two secrets gets two names, and so do two logins: `kleya creds store codex --variable CODEX_API_KEY` stands beside `agent`. There are at most `SECRETS_MAX` stored secrets.
>
> **Variables.** A variable of a secret begins with a letter and consists of at most 128 characters of `A-Z`, `0-9` and `_`. It ends with `TOKEN`, `KEY`, `SECRET` or `PASSWORD`, with at least one character before that, or is one of these full names: `DATABASE_URL`, `MONGODB_URI`, `MYSQL_PWD`, `POSTGRES_URL` and `REDIS_URL`. It does not begin with `DYLD_`, `GIT_`, `JJ_`, `KLEYA_`, `LD_` or `SSH_`.
>
> Seven variables of presets are also valid, but only in a grant of their preset: the four of `git`, `AWS_ACCESS_KEY_ID`, `AZURE_CLIENT_ID` and `AZURE_TENANT_ID`. `kleya` checks each variable when it is stored, given in an option or read from the configuration (`2`). `kleya-noded` and `kleya-spaced` check it again, do not know the preset and so accept these seven in every packet, and refuse the whole packet if one variable is not valid.
>
> An error about a name or variable that is not allowed does not repeat what was typed. It can be the secret itself, as in `--preset npm=VALUE`. The error says that the name of a variable belongs there, and that a secret which was typed there is now in the history of the shell. For the same reason a usage error of `kleya creds`, or of a command with `--preset` or `--variable`, leaves out what was typed.
>
> **Which source counts.** For every name the order is `KLEYA_SESSION_PROVIDER`, the plugin `kleya-auth-<name>`, the binding in `[credentials]` or of the Space, the stored secret. Only the first one that exists is used. If that is not the stored secret, `store` and `status` say so on stderr.
>
> **Storage.** `~/.config/kleya/creds/secrets/<name>.json` holds the variable, the fingerprint and the time. On Linux it also holds the value, not encrypted, like the key file of a Space, so every program of the user can read it. On macOS the value is in the Keychain, service `dev.kleya.creds`, account `<name>`. The Keychain is reached through its API and never with the value as an argument of a program. macOS can ask at the screen before it gives the value to a `kleya` that did not store it, for example after an update. If stdin or stderr is not a terminal, `kleya` does not let macOS ask, sends nothing and exits `10`. `store` and `remove` also delete an item that another version of `kleya` has stored, and every item of this service and account if several keychains of the user have one. macOS does not say why it keeps an item, and the command then exits `74` and says what helps. If `store` is stopped after it has deleted the old value, the file has no value that matches it, so nothing is sent until the secret is stored again.
>
> Files below `creds/` have mode `0600` in directories with `0700`. Those of secrets and approvals are replaced atomically. One that is a symbolic link, belongs to somebody else, can be read by others or is not valid is not used, and neither is a directory of that kind: the command exits `2` and names the path. An approval that is not used counts as none, and the reason names its path. `store` replaces and `remove` deletes such a file of a secret without reading it.
>
> **Fingerprint.** `store` makes a random salt of 32 bytes and keeps it in the file. The fingerprint is the first 16 hexadecimal digits of the BLAKE3 digest of the value, keyed with the salt. It says which stored value is meant and does not help somebody without the file to guess a short password. Each `store` gives a new one, also for the same value. If a value does not match the fingerprint in its file, it is not used (`2`). `describe` returns `<name>:<fingerprint>` as the identity, and `verified` means only that the operator stored the secret on this machine.
>
> **Expiry.** Kleya does not know when a stored secret ends and does not claim to. `expires` is the time at which Kleya wipes its copy in a daemon: `SECRET_COPY_HOURS` after the question, or what `--ttl-hours` says, from 1 to `SECRET_COPY_HOURS_MAX`. For a source with an expiry, `--ttl-hours` can only shorten it. A value outside the range is a usage error (`2`). A packet from several sources ends as a whole with the first of them. This source is the one exception from the rule that an expiry must come from the issuer.
>
> **Where it may go.** Only into the memory of one host for each consent: to one program, to the `kleya-spaced` of the host that `kleya space creds sync` names, or to `kleya-noded` for MCP servers. The operator consents at the terminal or [in advance](../11-credentials-and-sso.md). `--persist-s3` together with a stored secret is refused (`2`) before anything is asked or sent. Every member of a Space can read `grants/current.sealed`, also a Node with access to a single workspace, and whoever has read a stored secret can use it until its issuer ends it.
>
> **Core dumps.** `kleya creds store`, `kleya space creds sync`, every command with `--preset` and `kleya-spaced` forbid their core dumps before they hold a value. On macOS the limit is 0. On Linux it is 1 byte: with 0, the kernel still gives the memory to the program that `core_pattern` names, such as `systemd-coredump`, and with 1 it gives it to nobody. On Linux, `kleya space exec` makes itself undumpable until its program starts, and `kleyad serve` and `kleya-noded serve` for as long as they run, because a packet passes through both. Then they leave no core dump, and other programs of the same user cannot read their memory. macOS has nothing like it.
>
> **If a Node is not trusted any more**, `kleya node revoke` and `kleya space revoke` are not enough: the operator ends the secret at its issuer. Both commands say so and name the secrets that this Node got according to the list of deliveries. `kleya terminate` names them too, after the Node is gone, because a program there can have passed them on. If the list is not complete, all three say that.
>
> ## Secrets for programs
>
> Every command that starts a program on a Node takes `--preset NAME[=VARIABLE]`, once for each secret. Only the programs that this command starts get them. `VARIABLE` gives the value another variable for this one use, such as `--preset npm=NODE_AUTH_TOKEN`, under the same rule. It is refused for `git`, `aws` and `azure`, which have several values. A name can be given twice with two variables.
>
> | Command | Which programs get the values |
> |---|---|
> | `kleya node exec`, `kleya node harness` | The program |
> | `kleya connect` | The login shell, and so everything that is started in it |
> | `kleya node apply` | The script and every command of the `RemoteJob` |
> | `kleya node terminal` | The terminal adapter on the Node. Whether it passes them to the program is up to it: a terminal server that runs already keeps its own environment, and one that the adapter starts keeps the values for all its later sessions. With `--local-adapter`, the options go to the `kleya node harness` in the new terminal, which asks there |
> | `kleya launch` | The job and the shell of `--connect`. Without either, and with `--enrollment fingerprint`, `--preset` is refused (`2`) |
>
> `kleya space exec` has no `--preset`, because it runs on the host where its program runs. It gets what `kleya space creds sync SPACE --preset NAME[=VARIABLE]... [--node HANDLE]` has brought to that host, for every program that is started in the Space there. MCP servers of a Library get theirs with `kleya library creds sync`.
>
> **All or nothing.** If one secret is missing, has ended, is refused or cannot be delivered, none is sent and no program starts. stderr names the secret and the command that helps. Two secrets for the same variable are refused (`2`), and so are two variables of the `agent` preset, whichever names they have. A program thus gets one login, which the operator chooses: `--preset agent -- claude` or `--preset codex -- codex exec`. A command names at most `PRESETS_MAX` secrets. All of this holds for `kleya space creds sync` too.
>
> **The question.** Presets with an expiry ask one by one, as `kleya space creds sync` does. All stored secrets that no approval covers are in one question. An operator who wants only some of them declines and names fewer:
>
> ```text
> Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
>   agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55
>   npm    NODE_AUTH_TOKEN          8c11d0e2a97b3f46
> Send them to node 'dev' (i-0123456789abcdef0) for one program? [y/N]
> ```
>
> It ends with `for one job?` for `kleya node apply`, and with `for one shell?` for `kleya connect`. `kleya launch` asks to send them `to the new node 'dev' for its job and its shell?`, or for one of the two. For `kleya space creds sync` it ends with `for programs in space 'work', until 2026-12-27 18:30 UTC? [y/N]`. A Node that waits for its first contact is paired before the question, so that it names a machine that is known.
>
> **Delivery.** The same four steps serve every preset, `kleya space creds sync` and MCP servers. For the last two, a daemon keeps the copy, and steps 2 and 4 are left out:
>
> 1. `kleya` resolves the handle once, to a `HostBinding`, and keeps to it even if another Node gets the name later. It checks the sources, variables and approvals, asks what no approval covers, and gets the values. The question names the Node and its immutable host ID. `kleya launch` checks and asks before it contacts the provider, and gets the values once the Node is ready.
> 2. It opens the `kleya/node/1` session in which the program will start. A Node of [another revision](../core/specs/02-transport-and-alpn-router.md#inbound-dial-fairness-and-connection-parking) is refused there, before it has got anything (`74`, with `kleya node update`), and so is one that is not ready (`8`), unless that is ignored. If `KLEYA_ALLOW_REVISION_MISMATCH=1` admits another revision, `kleya` first asks for `health`. An older `kleya-noded` says that all is well whatever it is sent, but not in the present form, and gets nothing (`74`).
> 3. It reads the binding, the approvals and the clock again. If the binding is gone or not `paired` any more, or has another `nonce` or `node_endpoint`, nothing is sent (`2`). The same holds if an approval that was needed has ended (`10`). A secret about which a person has just answered needs none. Then it [records the delivery](../11-credentials-and-sso.md) of each stored secret, writes the line of each that goes without a question, looks at the same things once more, because both can wait, and sends `run-credentials` with an identifier of 32 random bytes in `CoreFrame::CapabilityControl` over `kleya/core/1`, after its post-quantum handshake.
> 4. The `Run`, `Shell`, `Terminal` or `Apply` request names the identifier. `kleya-noded` puts the values into the environment of the program and forgets them. For a job it keeps them until the last step has started. For an identifier that it does not hold it starts nothing, and gives the reason `credentials of this run are gone`; `kleya` exits `74`.
>
> `kleya launch` delivers to the job and to the shell separately, with steps 2 to 4 for each, and gets the values anew for each. `kleya-noded` wipes a packet that no request has named within `RUN_CREDENTIALS_SECONDS`, and holds at most `RUN_CREDENTIALS_MAX`. A packet of a run is at most `RUN_CREDENTIALS_BYTES_MAX`, less than the 48 KiB of others, because it has to fit one IPC frame after base64. A packet that is too many, too large, expired or under an identifier in use is refused.
>
> **What a variable does not protect.** The program and everything that it starts inherit the values. Every other program of the same user on the Node can read them from the running process. A program can print or store them, and files in the directory where it runs can make it send them elsewhere: an `.npmrc` in a repository decides which registry gets the token of `npm`. Kleya cannot take them back, also not with `kleya node revoke`. Kleya itself never puts a value into the arguments of a program, a log, an error message, the output of `status`, a shell profile or any file on a Node.
>
> ## Required presets
>
> `required_presets` in the [configuration](../03-configuration.md) of the operator names what the programs in a workspace always need. `kleya node harness --space` and the shell of `kleya launch --space --connect` then behave as if each entry had been given as `--preset`: with the same question or approval, and without a start if one is missing. A `--preset` with the same name on the command line replaces the entry. Jobs run outside of the workspace and do not get them.
>
> An entry is a name and optionally a variable, never a value. Kleya reads such a list only from the configuration file that it finds by itself in `~/.config/kleya/`. In a file that `--config` or `KLEYA_CONFIG` names, `required_presets` is an error (`2`), because a repository can bring both that file and the setting that names it. Kleya also reads none from a file in a workspace or Space, a `RemoteJob` or a `RemoteMachine`. An agent or a commit can change those. If a repository needs a secret, its documentation says so and the operator decides.
>
> ## Approval in advance
>
> `kleya creds approve NAME...` allows Kleya to send these stored secrets without a question to the Nodes that this machine launches, for a limited time. An agent or script on the operator's machine can then replace a Node with nobody at the terminal.
>
> ```text
> kleya creds approve NAME... [--hours HOURS]
> kleya creds approve --end [NAME...]
> ```
>
> **Giving it.** The operator names each secret, and nothing approves all of them. The command reads them, says what it allows and asks. The answer defaults to no and counts for all names:
>
> ```text
> Programs on these Nodes can read and keep these secrets, and each works until its issuer ends it, also after this approval has ended:
>   agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55
>   npm    NPM_TOKEN                8c11d0e2a97b3f46
> Send them without asking to every Node that this machine has launched or launches, for 12 hours, until 2026-12-27 06:30 UTC? [y/N] (60 s, then no)
> ```
>
> stdin and stderr must both be terminals, and what was typed before the question does not count. There is no `--yes`, no variable and no configuration key that gives an approval. Each secret has at most one approval, and a new one replaces it. If one is in force, a line before the question says until when, so a no shows it and leaves it as it is. If a secret is stored again or removed while the question waits, or the clock is set back or passes the end, nothing is approved (`2`). stdout has a line for each approval, and stderr says that every program of the user can use it. If a Space has a source of its own for a name, stderr says that the approval does not count there. `--end` ends the approvals of the names, or all without a name. It asks nothing, needs no terminal, and succeeds if there is none.
>
> **What it covers.** A secret goes without a question if all of this is true:
>
> - It comes from the source `stored`, and the fingerprint of the value that is about to be sent is that of its approval. The variable of a single use does not matter. What a plugin, binding or preset with an expiry supplies is not covered.
> - It is for a program or, with `kleya space creds sync --node`, for the programs in a Space. MCP servers need an approval of their own.
> - The Node was launched by this machine and enrolled by itself: its `HostBinding` here is `paired` and has the enrollment `secret`. Only a machine that could open the secret of that launch gets such a binding. It does not matter whether the launch was before or after the approval. A name counts for nothing, so a Node that somebody else launched in the same account has no binding here and gets nothing. A machine that was enrolled with a fingerprint is not covered, also not one that took the place of a launch or of a binding that was removed. Neither is this machine itself.
> - The copy on the Node ends after at most `SECRET_COPY_HOURS`. A longer `--ttl-hours` needs a person.
> - The approval has not ended.
>
> Storing or removing a secret therefore ends its approval, and `store` says so on stderr. Each `store` makes a new fingerprint, so the approval does not come back when the same value is stored again.
>
> Nothing is sent unless a command or `required_presets` names the secret. If a command names others too, those still ask. Each secret that goes without a question writes a line to stderr before anything is sent:
>
> ```text
> sending npm as NODE_AUTH_TOKEN (8c11d0e2a97b3f46) to node 'dev-2' (i-0123456789abcdef0) without asking: approved until 2026-12-27 06:30 UTC
> ```
>
> **Three different ends.** `kleya creds approve --end` says on stderr that Nodes which got a secret can still use it, that `kleya creds status` names them, and that only the issuer can end that:
>
> | What ends | When | What it means |
> |---|---|---|
> | The approval | After its hours, with `--end`, or when the secret is stored again or removed | Kleya asks again before it sends the secret to any Node. Nodes that have it keep it |
> | The copy that a daemon on a Node holds | At most 24 hours after a delivery under an approval, otherwise after `--ttl-hours`, or with `kleya space creds revoke SPACE --node HANDLE` | New programs do not get the secret from Kleya. Programs that have it keep it for as long as they run, and can have stored it |
> | The secret itself | When its issuer ends it, which the operator can ask for there | It works nowhere any more. Nothing else helps if a Node that had it is not trusted |
>
> **Time.** The end is a time of day on the operator's machine, so an approval also ends while the machine sleeps. If the clock shows a time before the approval was given, the approval is not used. A clock that is set back to a later time than that is not noticed, and the approval lasts longer by as much. The copy on a Node does not: if the clock is set back while a command runs, so that the copy would last longer than `SECRET_COPY_HOURS`, nothing is sent (`10`). A delivery that has passed step 3 is completed. If the machine falls asleep in that moment, that can be after it wakes up.
>
> **Storage.** `~/.config/kleya/creds/approvals/<name>.json` holds the approval of one secret, on macOS too, and not its value. A file with a time outside the limits is not valid. `--end` deletes and a new approval replaces a file without reading it further.
>
> **What this protects against.** The approval sets bounds for a program that makes mistakes: one that goes on for days, or names a secret or a machine that the operator did not mean. It does not limit the number of Nodes. A Node cannot use, see or extend an approval, and neither can another user of the machine. It does not stop a program of the same user on the operator's machine that sets out to get a secret, and that includes an agent that runs there. Such a program can write the approval itself, answer the question through a terminal that it opens, or start `kleya` with another environment. On Linux it can read the secret directly. Kleya does not sign the file, because the same program could use the key. And whoever has the secret on a Node can pass it on.
>
> ## Deliveries of stored secrets
>
> `~/.config/kleya/creds/deliveries.jsonl` has one line for each delivery of a stored secret to a Node, with an approval or after a question: the time, the name of the Node that the command used and its immutable host ID, the name of the secret, the variable, the fingerprint, whether an approval covered it, and until when a daemon on the Node keeps a copy. That time is absent for a delivery to one program. The value is never in the list. What another source supplies ends by itself and is not listed.
>
> - Kleya only adds lines at the end. One write brings the entries of a command, with a line feed before and after them, and they are on the disk before anything is sent. Empty lines mean nothing. If that fails, nothing is sent (`74`). Two commands at once therefore need no lock.
> - A delivery that fails after its entry stays in the list, because the Node may have got the secret.
> - A line that cannot be read, for example after a power failure, stops no delivery and harms no other line. Every command that reads the list names the file and the line, and says that the list is not complete.
> - If the file is of the kind that is not used (see Storage above) or has reached `DELIVERIES_BYTES_MAX`, no stored secret is sent (`2`). The message has the command that helps: `mv -n ~/.config/kleya/creds/deliveries.jsonl ~/.config/kleya/creds/deliveries-<time>.jsonl`, with the Unix time filled in. The next delivery begins a new file. Commands that read the list read every `deliveries*.jsonl`, so the old entries still count.
> - Ending an approval, storing or removing a secret, and revoking or terminating a Node keep the list, because it says who may still have a secret.
>
> `kleya creds status [NAME] [--json]` prints one line for each stored secret with its variable, fingerprint and the end of its approval if one is in force, and then the Nodes that got one, the newest delivery first. Repeated deliveries of the same value in the same variable to the same host ID are one line, with the last delivery and the latest end of a copy. With a name it prints only what concerns that secret, also if it is not stored any more. It reads no value, needs no Keychain and never asks:
>
> ```text
> secret  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55  approved until 2026-12-27 06:30 UTC
> secret  npm    NPM_TOKEN                8c11d0e2a97b3f46  not approved
> sent    2026-12-26 19:12 UTC  dev-2  i-0123456789abcdef0  npm    NODE_AUTH_TOKEN          8c11d0e2a97b3f46  asked     one program
> sent    2026-12-26 18:31 UTC  dev-2  i-0123456789abcdef0  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55  approved  copy until 2026-12-27 18:31 UTC
> ```
>
> The columns are separated by single tabs. Names of Nodes are [escaped](../design-guidelines.md#text-from-other-hosts). `--json` prints a `CredsStatus` in a `data` envelope. If a file or a line of the list cannot be used, the rest is printed, stderr names it and the exit code is `2`. In JSON, `complete` is `false` if that concerns the list.
>
> ## Limits and exit codes of `kleya creds` and `--preset`
>
> | Limit | Value | Meaning |
> |---|---|---|
> | `SECRET_BYTES_MAX` | 8,192 | Characters of one value |
> | `SECRETS_MAX` | 64 | Stored secrets |
> | `PRESETS_MAX` | 16 | Secrets for one command, and entries of one workspace in `required_presets` |
> | `SECRET_COPY_HOURS` | 24 | Life of a copy in a daemon without `--ttl-hours`, and the longest under an approval |
> | `SECRET_COPY_HOURS_MAX` | 168 | Longest `--ttl-hours`. The shortest is 1 |
> | `APPROVAL_HOURS` | 12 | Length of an approval without `--hours` |
> | `APPROVAL_HOURS_MAX` | 168 | Longest approval. The shortest is 1 hour |
> | `APPROVAL_PROMPT_SECONDS` | 60 | Wait for the answer to `approve` |
> | `DELIVERIES_BYTES_MAX` | 67,108,864 | Size at which `deliveries.jsonl` takes no more entries. With one entry each minute it is reached after some four months |
> | `RUN_CREDENTIALS_SECONDS` | 60 | How long `kleya-noded` waits for the request that names a packet |
> | `RUN_CREDENTIALS_MAX` | 16 | Packets that wait in `kleya-noded` |
> | `RUN_CREDENTIALS_BYTES_MAX` | 32,768 | Serialized packet of a run |
>
> If no approval covers a delivery, a command on a terminal asks. If there is an approval that does not cover it, a line before the question says why. Without a terminal nothing is sent, and stderr has the reason and the command that helps. In place of `No program was started` it says `Nothing was sent` or `Nothing was launched` where that is what is true. A reason that no approval changes, such as a Node that was enrolled by hand, is named first and without `kleya creds approve`:
>
> ```text
> npm (8c11d0e2a97b3f46) was not sent to node 'dev-2' (i-0123456789abcdef0): its approval ended at 2026-12-27 06:30 UTC. No program was started. The operator can give a new one at a terminal: kleya creds approve npm
> npm is not stored on this machine. No program was started. Store it with: kleya creds store npm --variable NPM_TOKEN
> agent is not stored on this machine. No program was started. Get a token with: claude setup-token, and store it with: kleya creds store agent
> ```
>
> | Situation | Exit |
> |---|---|
> | Nobody can be asked, and there is no approval, or it has ended, is for another value, does not cover this Node, use or `--ttl-hours`, or the clock was set back | `10` |
> | A question that was declined, interrupted or, for `approve`, not answered in time; `approve` without a terminal | `10` |
> | A name without a source; a name or variable that is not allowed; two secrets for one variable or two logins; a grant that has ended; more than a limit allows | `2` |
> | `approve` on a Node, for a name that is not stored or that a plugin or binding supplies, or without a name; `--hours` outside its range or with `--end`; a secret that was stored again or removed, or a clock that was set back or passed the end, while the question of `approve` waited | `2` |
> | A file that is not used, as described under Storage and Deliveries | `2` |
> | An approval cannot be stored or deleted, or a delivery cannot be recorded or sent; a Node that does not take a packet, or no longer has it when the program is to start | `74` |
> | Interrupted after the question, while the command waits for the Node or the program | `130` |

### `.specs/11-credentials-and-sso.md` → Browser-based login (Modify)

Current text:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code.

Becomes:

> Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. The only secrets of the operator that it keeps are the [stored ones](../11-credentials-and-sso.md), which the operator pastes and Kleya neither obtains nor renews.

### `.specs/11-credentials-and-sso.md` → Assumptions and open questions (Modify)

In the decision *Credential ownership*, current text:

> **Enable native session consumption only.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping.

Becomes:

> **Enable native session consumption only, with exceptions.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping. The exceptions are the secrets that the operator stores, because subscriptions of coding agents, registries and many other services offer no session that a tool could hand over.

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the last paragraph, current text:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced` (or future capability daemons)

Becomes:

> Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced`, or to `kleya-noded` for the programs of one command,

### `.specs/11-credentials-and-sso.md` → Session provider contract (Modify)

In the table of presets, current text:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` or `OPENAI_API_KEY` |

Becomes:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` or `OPENAI_API_KEY` |

And a row at the end of that table:

> | Any other name | One value, in one variable that passes the rule under "Stored secrets" |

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
> | Secrets of the command | Those of `--preset` and `required_presets`, for a program, a shell, a terminal adapter or every step of a job. If they have a variable of the `agent` preset, the other variables of that preset are removed, so that a program never has two logins |
>
> If a program is not found, the reason names it and the `PATH`: `program 'codex' not found in /home/ec2-user/.local/bin:…`. A program that was named with a `/` is not sought there, and the reason has no `PATH`. Pipes, a PTY, the steps of a job and a remote `TerminalAdapter` give the same reason. A reason has at most 200 characters: of a program name with more than 100 the end is kept, and a reason that was cut ends in `…`.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Replay protection, start semantics and readiness (Add)

A new section "Control socket" after this one. Library adds a section of the same name. Whichever is merged second adds its requests to the text and the types of the first:

> ## Control socket
>
> `<run>/caps/nodes/default.sock` accepts one `NodeControlRequest` for each connection and answers with a `NodeControlReply`. The paired controller reaches it with `CoreFrame::CapabilityControl` over `kleya/core/1`. `health` returns the revision. A request that is not valid gets `invalid`, whose reason quotes nothing from the request. No request returns a value that was stored.
>
> `run-credentials` stores a `SessionPacket` under an identifier for one later `Run`, `Shell`, `Terminal` or `Apply`, as described in [Secrets for programs](../11-credentials-and-sso.md). Processes of the same user on the Node can reach the control socket too. They can add a packet, and so fill all places until those are wiped, but no request reads or replaces one. This is no boundary between programs of that user: one that ends `kleya-noded` and takes over its socket gets the packets that are sent from then on, as it could also read them from the program that they are for. `kleya-noded` refuses a packet with a variable that a secret may not have. It never learns the name under which the operator keeps a secret. A request takes its packet when `Start` arrives, after the checks for replay and readiness, so a repeated operation ID takes nothing.

### `.specs/nodes/specs/02-machine-and-jobs.md` → Job execution (`RemoteJob`) (Modify)

Current text:

> (never inheriting controller, SSH, AWS, or session credentials)

Becomes:

> (never inheriting controller, SSH, AWS, or session credentials), and with the secrets that the operator names with [`--preset`](../11-credentials-and-sso.md) for this run. A `RemoteJob` cannot name a secret itself

### `.specs/nodes/specs/02-machine-and-jobs.md` → Terminal adapters (`TerminalAdapter`) (Add)

> With `--preset`, a remote adapter gets the secrets in its environment, and it depends on the adapter whether the program in the terminal gets them. With `--local-adapter`, `kleya` passes the options on to the `kleya node harness --pty` that it starts in the local terminal, and sends nothing itself.

### `.specs/05-bootstrap-rendering.md` → Template body (Modify)

Current text:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, and optionally `xterm-ghostty` terminfo via `tic`.

Becomes:

> installs zsh, GitHub CLI, tmux, Rust, Node, jj, Python, uv, Claude Code, Codex, and optionally `xterm-ghostty` terminfo via `tic`. It sets `hasCompletedOnboarding` in `~/.claude.json` and keeps the other fields, which the installer of Claude Code may have written, because Claude Code otherwise shows its login screen even if the environment has a token. The installer of Codex runs only if it was downloaded whole. If it fails, or takes longer than five minutes and is killed, or if this setting fails, the bootstrap removes what an unfinished installation left, goes on and writes a warning to its log. Another harness is installed by a `RemoteJob` into `~/.local/bin`, which is on the `PATH` of programs.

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

> - **Author.** Each of name and email comes from the `git` preset if that was synced, or else from `SpaceConfig.author_template`, or else is `kleya-space-<ws>` and `<ws>@<space>.kleya.invalid`. In the last case `kleya space exec` says on stderr that commits get an invented author, and how to change that. The operator can leave out any variable of the preset, and the one for the other role (author or committer) then stands in for it. The certificate of the signing key names the author of the Space, not that of the preset, and so does `kleya space verify-commit`. If the Space is attached again with another author, the next signature gets a new certificate, or the first one after the store can be reached again. `JJ_USER` and `JJ_EMAIL` have the values of the author.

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
> - **Who can read a persisted packet.** Every member, also one whose grant covers a single workspace, so the consent question says `every host of space 'work', also later ones` in place of the Node. A member keeps what it has read. One with write access to the bucket can also put a deleted packet back, which hosts that attach or restart after that use until it expires or the keys are rotated. For this reason a [stored secret](../11-credentials-and-sso.md) is never persisted.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Three lines of the command block change. Current text:

> ```text
> kleya space creds sync <name> --preset <preset>... [--persist-s3] [--node <handle>]
> ```

Becomes:

> ```text
> kleya space creds sync <name> --preset <name[=variable]>... [--ttl-hours <hours>] [--persist-s3] [--node <handle>]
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

> The program starts in `ws/<ws>` of the mount, or in the current directory if that is inside this workspace. If the Space is not mounted, `exec` starts nothing and exits `2` with the command that mounts it. Without a program it starts the login shell of the user. With `--no-watch`, `exec` replaces itself by the program, so that signals and the exit status are those of the program. Variables of the synced packet replace those of the caller, and if it has one of the `agent` preset, the others of that preset are removed, so that a program never has two logins.
>
> `kleya node harness --space` and the shell of `kleya launch --space --connect` pass the hidden option `--own-variable VARIABLE` to `exec` on the Node, once for each variable of the secrets that they deliver. `exec` keeps these variables of its own environment and leaves out those of the packet. If one is of the `agent` preset, it leaves out all of that preset from the packet. `JJ_USER` and `JJ_EMAIL` follow `GIT_AUTHOR_NAME` and `GIT_AUTHOR_EMAIL`. An operator who names a secret for one program so gets it whatever the Space has. If an own variable is absent from the environment, nothing is started (`74`).
>
> `kleya-spaced` refuses a packet with a variable that a [secret may not have](../11-credentials-and-sso.md), instead of leaving it out.

### `.specs/cli/specs/03-provisioning-and-orchestration.md` → Cross-capability workflows (Modify)

Current text:

> 5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly.

Becomes:

> 5. Applies `RemoteMachine`, runs `RemoteJob`, and opens the shell or harness inside `~/space/<space>/ws/<ws>` when `--connect` is requested, then closes the `kleya-node-<p>` plugin cleanly. The shell or harness is an ordinary `kleya/node/1` run of `kleya space exec --ws <ws> --no-watch <space> -- <program>` on the Node, with `kleya` from the `PATH` of programs, so it has the credentials and author of the Space. `kleya node harness --space` does the same. Neither `kleya-noded` nor its protocol knows about Spaces. `RemoteJob` runs outside of the workspace, as before. Both get the secrets of [`--preset`](../11-credentials-and-sso.md), and the shell or harness also those that `required_presets` names for the workspace.

### `.specs/07-error-model.md` → Exit-code mapping (Modify)

Current text:

> | 10 | `UserAborted` | Confirmation or interactive consent declined, or not given in time |

Becomes:

> | 10 | `UserAborted` | Confirmation or interactive consent declined, not given in time, or needed where nobody can be asked and no [approval in advance](../11-credentials-and-sso.md) covers it |

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Add)

After the paragraph on machine settings, jobs and `--connect`:

> `--preset NAME[=VARIABLE]` gives [secrets](../11-credentials-and-sso.md) to the job and to the shell. The shell in a Space also gets those that `required_presets` names. Before the provider is contacted, `kleya` checks that each has a source and an approval, or asks. A missing secret (`2`) or consent (`10`) therefore launches nothing. If an approval or a grant ends before the Node is ready, nothing is sent, the job or shell and everything after it is left out, and stderr names the command that goes on. The Node keeps running. With `--dry-run`, sources are checked, and nothing is asked or sent.

### `.specs/03-configuration.md` → Canonical schema (Modify)

Added to the example, after `[credentials]` and its entries:

> [required_presets]
> # Secrets that programs in a workspace always need. Names and variables only, never values.
> work = ["npm"]                                    # every workspace of the Space `work`
> "work/agent-1" = ["npm=NODE_AUTH_TOKEN", "agent"] # this workspace, instead of the line above

Current text:

> on `default_provider`, `capabilities`, `credentials`, and `providers`, while keeping

Becomes:

> on `default_provider`, `capabilities`, `credentials`, `required_presets`, and `providers`, while keeping

### `.specs/03-configuration.md` → Built-in defaults, Validation (Add)

> | `required_presets` | `{}` | Secrets that `kleya node harness --space` and the shell of `kleya launch --space --connect` need. See [Required presets](../11-credentials-and-sso.md) |

> - `required_presets` keys are the name of a Space, or a Space and a workspace with `/` between them. The entry of a workspace replaces that of its Space, and an empty list says that it needs none. Each list has at most `PRESETS_MAX` entries of the form `NAME[=VARIABLE]`, which are checked like `--preset`. Whether a secret exists is checked when a program starts.

### `.specs/01-domain-model.md` → Identifiers and names (Add)

> | `SecretName` | `^[a-z][a-z0-9-]{0,31}$` | 32 | [model/primitives.rs](../../crates/kleya-core/src/model/primitives.rs) |

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After the paragraph on `kleya space init`:

> Without `--author-name` and `--author-email`, `init` takes `user.name` and `user.email` from the global Git settings of the user as `author_template`, if both exist. Files that these include count too. stdout ends with `commits are made as 'Name <email>'`, or with a line that starts with `no author: commits get an invented one` and names the two options, `author_template` and its file. It does not suggest a second `init`, which would be refused. Git settings that contain `{workspace}`, or that are not a valid author, are not taken: the first would be replaced in commits, although the user has it literally.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Add)

After "Default lease mode":

> **Mountpoint on a Node.** `kleya space attach --node`, `kleya launch --space` and `kleya node harness --space` mount the Space where it was mounted there before, or else at `~/space/<name>` of the Node's user, which `kleya-spaced` resolves. `--mountpoint <PATH>` of `kleya space attach` replaces that. `kleya space attach --no-mount` attaches the Space without a mount, for a Node that may not mount or that only serves chunks to others. A Space that is mounted already stays where it is, and `--mountpoint` with another path or `--no-mount` is then refused (`2`). If the directory exists and is not empty, nothing is mounted and the command fails (`2`). A `.DS_Store` of the macOS Finder does not count.
>
> `kleya-spaced` applies the last two rules to every `attach-grant`, because it cannot tell a Node from the machine of the owner. `kleya space mount` therefore follows them too. A Space attached with `--no-mount` forgets where it was mounted before.

### `.specs/02-cli-surface.md` → Subcommands (Add)

`kleya creds <store|remove|approve|status> ...` becomes a line of the list after `kleya space`, `[--preset NAME[=VARIABLE]]...` is added to `kleya launch` and `kleya connect`, and this follows the list:

> ```text
> kleya creds store NAME [--variable VARIABLE]
> kleya creds remove NAME
> kleya creds approve NAME... [--hours HOURS]
> kleya creds approve --end [NAME...]
> kleya creds status [NAME] [--json]
> kleya node exec HANDLE [--preset NAME[=VARIABLE]]... -- ARGV...
> kleya node harness HANDLE [--preset NAME[=VARIABLE]]... [--pty] [--space SPACE ...] -- ARGV...
> kleya node terminal HANDLE [--preset NAME[=VARIABLE]]... [--local-adapter FILE] -- ARGV...
> kleya node apply HANDLE FILE [--preset NAME[=VARIABLE]]...
> kleya space attach NAME --node HANDLE [--mountpoint PATH | --no-mount] ...
> kleya space creds sync NAME --preset NAME[=VARIABLE]... [--ttl-hours HOURS] [--persist-s3] [--node HANDLE]
> kleya space exec NAME --ws WS [--no-watch] [-- COMMAND...]
> ```
>
> `--preset` means the same for each of them: see [Secrets for programs](../11-credentials-and-sso.md). It needs a terminal for the consent, unless an approval covers the secret.

### `.specs/02-cli-surface.md` → Output conventions (Add)

After the bullet on confirmation prompts:

> - `kleya creds approve` asks like the second question of `terminate`: only when stdin and stderr are both terminals, with a time limit, and without input typed before. No option answers it. The approval that it stores replaces later questions, and only those about the secrets that it names. `kleya creds status --json` emits a single-record `data` payload.

### `.specs/cli/specs/01-command-tree.md` → Subcommand groups and dependency requirements (Add)

A row after "Self-update":

> | **Stored secrets** | `kleya creds store\|remove\|approve\|status` | No | None |

---

## Type changes

[`canonical-types.schema.json`](../canonical-types.schema.json) gets the first four definitions, and `SessionSources` and `Config` change. `SessionSource.provider` stays as it is, because `stored` cannot be bound. `SessionPacket.values` gets `propertyNames` with a reference to `CredentialVariable`:

```json
{
  "$defs": {
    "SecretName": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$", "maxLength": 32 },
    "SecretVariable": {
      "description": "Environment variable of a secret. The full names are a password, or an address that has its own login in it.",
      "type": "string",
      "maxLength": 128,
      "anyOf": [
        { "pattern": "^(?!(DYLD|GIT|JJ|KLEYA|LD|SSH)_)[A-Z][A-Z0-9_]*(TOKEN|KEY|SECRET|PASSWORD)$" },
        { "enum": ["DATABASE_URL", "MONGODB_URI", "MYSQL_PWD", "POSTGRES_URL", "REDIS_URL"] }
      ]
    },
    "CredentialVariable": {
      "description": "Variable in a SessionPacket. The seven names of the enum are only valid in a grant of their preset, which the receiver of a packet cannot check.",
      "anyOf": [
        { "$ref": "#/$defs/SecretVariable" },
        {
          "enum": [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "AWS_ACCESS_KEY_ID",
            "AZURE_CLIENT_ID",
            "AZURE_TENANT_ID"
          ]
        }
      ]
    },
    "PresetUse": {
      "description": "NAME or NAME=VARIABLE, as in --preset.",
      "type": "string",
      "maxLength": 161,
      "pattern": "^[a-z][a-z0-9-]{0,31}(=(?!(DYLD|GIT|JJ|KLEYA|LD|SSH)_)[A-Z][A-Z0-9_]*(TOKEN|KEY|SECRET|PASSWORD)|=(DATABASE_URL|MONGODB_URI|MYSQL_PWD|POSTGRES_URL|REDIS_URL))?$"
    },
    "SessionSources": {
      "$comment": "propertyNames also accepts names that are not a preset.",
      "type": "object",
      "default": {},
      "propertyNames": { "$ref": "#/$defs/SecretName" },
      "additionalProperties": { "$ref": "#/$defs/SessionSource" }
    },
    "Config": {
      "$comment": "Adds required_presets.",
      "type": "object",
      "description": "Top-level provider-neutral loaded configuration. Source format may be TOML, YAML, JSON, or JSONC.",
      "additionalProperties": false,
      "properties": {
        "default_provider": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/PluginName" }], "default": null },
        "capabilities": { "$ref": "#/$defs/CapabilitiesCfg" },
        "credentials": { "$ref": "#/$defs/SessionSources" },
        "required_presets": {
          "type": "object",
          "default": {},
          "propertyNames": { "pattern": "^[a-z0-9][a-z0-9-]{0,62}(/[a-z0-9][a-z0-9_-]{0,62})?$" },
          "additionalProperties": {
            "type": "array",
            "maxItems": 16,
            "uniqueItems": true,
            "items": { "$ref": "#/$defs/PresetUse" }
          }
        },
        "providers": {
          "type": "object",
          "description": "Opaque per-plugin configuration tables validated strictly by each kleya-node-<name> plugin.",
          "propertyNames": { "$ref": "#/$defs/PluginName" },
          "additionalProperties": { "type": "object" },
          "default": {}
        }
      }
    }
  }
}
```

[`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json) gets these definitions. The variants `run`, `shell`, `terminal` and `apply` of `NodeRequest` get the optional property `credentials`, a `RunCredentialsId`. `health` keeps the fields of today's reply and gets `kind`:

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

In [`spaces/specs/canonical-types.schema.json`](../spaces/specs/canonical-types.schema.json), the variant `attach-grant` of `SpaceIpcRequest` gets the optional property `headless`. `true` together with a `mountpoint` is answered with `invalid`. These two variants are replaced, the first in `SpaceIpcRequest` and the second in `SpaceIpcResponse`. `mountpoint` is absent if the Space is not mounted. If neither `mountpoint` nor `headless` is given, the daemon chooses the place as described above:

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

[`cli/specs/canonical-types.schema.json`](../cli/specs/canonical-types.schema.json) gets these definitions. `StoredSecret` and `SecretApproval` are files below `creds/`, `SecretDelivery` is one line of `deliveries.jsonl`, and `CredsStatus` is the output of `kleya creds status --json`. All times are Unix seconds. `value` is absent on macOS. An approval is refused if `expires` is not 1 to 168 hours after `given`:

```json
{
  "$defs": {
    "SecretFingerprint": { "type": "string", "pattern": "^[0-9a-f]{16}$" },
    "StoredSecret": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "variable", "fingerprint", "salt", "stored"],
      "properties": {
        "version": { "const": "1" },
        "variable": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretVariable" },
        "fingerprint": { "$ref": "#/$defs/SecretFingerprint" },
        "salt": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
        "stored": { "type": "integer", "minimum": 0 },
        "value": { "type": "string", "pattern": "^[!-~]+$", "maxLength": 8192 }
      }
    },
    "SecretApproval": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "fingerprint", "given", "expires"],
      "properties": {
        "version": { "const": "1" },
        "fingerprint": { "$ref": "#/$defs/SecretFingerprint" },
        "given": { "type": "integer", "minimum": 0 },
        "expires": { "type": "integer", "minimum": 0 }
      }
    },
    "SecretDelivery": {
      "type": "object",
      "additionalProperties": false,
      "required": ["time", "node", "host_id", "name", "variable", "fingerprint", "approved"],
      "properties": {
        "time": { "type": "integer", "minimum": 0 },
        "node": { "type": "string", "minLength": 1, "maxLength": 256, "description": "Name that the command used." },
        "host_id": { "type": "string", "minLength": 1, "maxLength": 128 },
        "name": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretName" },
        "variable": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretVariable" },
        "fingerprint": { "$ref": "#/$defs/SecretFingerprint" },
        "approved": { "type": "boolean", "description": "True if an approval covered it, false after a question." },
        "copy_until": { "type": "integer", "minimum": 0, "description": "Until when a daemon on the Node keeps a copy. Absent for one program." }
      }
    },
    "CredsStatus": {
      "type": "object",
      "additionalProperties": false,
      "required": ["secrets", "complete", "deliveries"],
      "properties": {
        "secrets": {
          "type": "array",
          "maxItems": 64,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["name", "variable", "fingerprint", "approval"],
            "properties": {
              "name": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretName" },
              "variable": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretVariable" },
              "fingerprint": { "$ref": "#/$defs/SecretFingerprint" },
              "approval": {
                "description": "Null if no approval is in force.",
                "anyOf": [
                  { "type": "null" },
                  {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["expires"],
                    "properties": { "expires": { "type": "integer", "minimum": 0 } }
                  }
                ]
              }
            }
          }
        },
        "complete": { "type": "boolean", "description": "False if a file or a line of the list of deliveries could not be read." },
        "deliveries": {
          "description": "Newest first. The last delivery for each host ID, name, variable and fingerprint, with the latest copy_until of all.",
          "type": "array",
          "items": { "$ref": "#/$defs/SecretDelivery" }
        }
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
claude setup-token                              # sign in in the browser and copy the token that it prints
kleya creds store agent                         # paste it
kleya creds store npm --variable NPM_TOKEN      # any other secret
```

For each new Node:

```bash
kleya launch --name dev
kleya node harness dev --pty --preset agent -- claude
kleya node exec dev --preset npm=NODE_AUTH_TOKEN -- npm ci
```

With a Space whose programs always need the registry token, the operator writes `work = ["npm"]` under `[required_presets]` in `~/.config/kleya/config.toml` once. This then sends both:

```bash
kleya node harness dev --pty --preset agent --space work --ws agent-1 -- claude
```

For agents that are started by scripts or other agents, in a Space without `required_presets`:

```bash
kleya space creds sync work --preset agent --node dev      # asks once, valid for 24 hours
kleya node harness dev --space work --ws agent-1 -- claude -p "…"
```

So that an agent on the own machine can replace a reclaimed spot Node alone, the operator allows it before leaving:

```bash
kleya creds approve agent npm --hours 12        # asks once
```

The agent then needs nobody at the terminal:

```bash
kleya space ws attach work agent-1 --takeover     # the lost Node still holds the workspace
kleya space ws release work agent-1
kleya launch --name dev-2 --space work --ws agent-1
kleya node harness dev-2 --preset agent --preset npm --space work --ws agent-1 -- claude -p "…"
```

The agent runs `kleya creds status --json` first. If it shows no approval that lasts long enough, the agent asks the operator before it launches a Node that it could not use.

A Node that is reclaimed does not release its workspace, and neither `kleya launch` nor `kleya node harness` takes one over. The first two commands do that on the own machine, where the Space has to be mounted. If the old Node still runs after all, it loses the workspace, and its unstored edits go to a quarantine. With a workspace that nobody holds, the last two commands are enough.

What an approval cannot help with, and the agent then has to wait for the operator:

- The sign-in for the provider or the bucket has ended, such as an AWS SSO session.
- The key store of the Space or the Keychain asks at the screen.
- The approval has ended. `kleya node harness` then exits `10`, and the new Node keeps running without the agent.
- The program needs a credential that is issued anew and expires, such as `aws` or `github` from their own sources.
- The program needs keys of MCP servers from a Library, unless the operator has approved those for the servers.

Later the operator looks at which Nodes got what, and ends the approvals early if the work is done:

```bash
kleya creds status
kleya creds approve --end
```

Credentials that end by themselves, such as an AWS session, reach every Node of the Space through the bucket:

```bash
kleya space creds sync work --preset aws --persist-s3
```

A Node that was sent a packet directly with `kleya space creds sync --node` uses that one alone. `--preset` on `kleya node harness` gives a secret to its program only, so an agent that is started this way has both.

### Pull requests

Each is independent unless it says otherwise.

1. **Find the daemon.** `Settings::resolve` in `crates/node-daemon/src/process.rs` gets the runtime directory of the session context. `space/status.rs` calls `spaces_state_dir(false)`; it takes the Node's directory if the runtime directory is `/run/kleya`, and so does the worker of `kleya-spaced` for the lease marks. With that directory, `kleya` neither starts nor stops `kleyad`, which belongs to systemd: a second one would replace the sockets of the first and cut off the Node. It waits up to 10 seconds for a restart, and `kleya daemon stop` is refused (`2`). `kleyad serve` refuses this directory without `--system-node`, because a Node can have a newer `kleyad` and `kleya-noded` than `kleya`. A `kleya-spaced` that `kleya` starts gets `--run-dir`, and there also `--system-node`.
2. **Sign commits.** The rewrite of a first argument `-Y` in `main.rs`, the three options, the variable, and `sign_program` in `exec-env`. `--sign-program` of `kleya-spaced`, `DEFAULT_SIGN_PROGRAM` and `KLEYA_WORKSPACE` are removed. This pull request already changes the canonical pages and `sign_program` in the schema; the bullet on the author and the rest of `exec-env` come with their own pull requests.
3. **Author.** `space init` and `handle_exec_env`. This pull request already changes the canonical pages on the author.
4. **Enter the workspace.** After 1. `AttachOptions::to_enter` and the resolution in `finish_attach` of `service/attach.rs`; the start directory, `--no-watch` and login shell in `space/exec.rs`, for which `exec-env` returns the mountpoint; and the two callers in `node.rs`, `run_node_shell` and `run_node_exec`.
5. **Harnesses on Nodes.** The template, its snapshots and the message for a missing program. Codex is installed with `https://chatgpt.com/codex/install.sh` and `CODEX_NON_INTERACTIVE=1`. The script is downloaded to a file first, because a pipe would run the part that arrived before a connection broke. The template runs with `set -e` and `pipefail`, so this step is wrapped to end in a warning. The installer checks SHA-256 digests that it downloads itself, so the trust is in the site, as with Claude Code. The test of the space left in the user data stays green.
6. **Stored secrets.** `kleya creds store`, `remove` and `status`, the source `stored`, the list of deliveries, and with them `kleya space creds sync --preset NAME[=VARIABLE]` and `--ttl-hours`.
   - The handle is resolved before the question: until then `dispatch_space_request` in `space.rs` resolved it after that, so the name could belong to another Node by then.
   - The rule for variables is one function in `kleya-core`, for `allowed` in `session.rs`, for `kleya-noded` and for `kleya-spaced`. In `kleya-spaced` it replaces `is_allowed_exec_env_key` for credentials.
   - `Choice::resolve` in `session/providers.rs` gets the source as the last one in its order. `valid_identity` and `compatible` in `sources.rs` treat a name that is not a preset like `agent`.
   - The files use `read_private_secret_file` and `write_private_atomic` in `bindings.rs`, and the directories come from `ensure_private_dir` of `kleya-ipc`. The list is opened with `O_APPEND` and `O_NOFOLLOW` and gets the same checks. Only `store` and `remove` lock, so that two at once cannot exceed `SECRETS_MAX` or remove each other's value. The list needs no lock.
   - The options are parsed after `clap`, whose errors repeat the value that was typed.
   - `SessionPacket` in `session.rs` derives `Debug`, which prints the values. It gets an implementation that does not, and so does every new type that holds one.
   - `kleya node revoke` and `kleya space revoke` read the list.
   - Until pull request 9, `status` shows `not approved` and `null` for every secret, `approved` is `false` in every entry, and a command that cannot ask exits `10`. A packet that does not fit one frame of the bus is refused (`2`) before it is recorded.
   - `kleya-spaced` wipes a packet at its expiry by itself, also if no program asks for it.
7. **Credentials for later hosts.** Reading `grants/current.sealed` in `space-daemon`. The digest in `AnnounceCredentials` tells a peer whether the object that it reads is the announced one. `handle_revoke_creds` ignores the error of the deletion now and returns it instead.
8. **`--preset` on every command that starts a program.** After 6, and after 4 for a Space. One group of options in `clap_args.rs`, flattened into `exec`, `harness`, `terminal`, `apply`, `connect` and `launch`, and one function that turns it into a packet and an identifier. `kleya-noded` adds the packet in one place, where `execute_program`, `execute_terminal` and the functions for the shell and the job call `Settings::resolve`. `NodeControlRequest` belongs here; Library adds to it. `handle_local_control` in `crates/node-daemon/src/bus.rs` ignores its payload today. An answer to `run-credentials` other than `ok` ends the command. The session is opened by `open_verified_node_session`, or by `open_session_to_run` for `exec`, `harness` and `connect`, before the packet is sent. Another revision of `kleya-noded` therefore never gets one, unless `KLEYA_ALLOW_REVISION_MISMATCH=1` admits it and it answers `health` in the present form. `kleyad serve` and `kleya-noded serve` make themselves undumpable on Linux. The identifier is taken when `Start` arrives, and that it is gone is told once the streams are open, because `kleya` reads no answer before that. `RawTerminal::enter` comes after the question and the notices. `--own-variable` belongs to this pull request. A compile-time assertion ties `RUN_CREDENTIALS_BYTES_MAX` to `IPC_FRAME_BYTES_MAX`.
9. **Approval in advance.** After 6 and 8. `kleya creds approve`.
   - The check is one function in `crates/kleya-cli/src/session/`. It gets the binding, the name, the fingerprint, the time and the hours of the copy, and returns either the approval or the reason why not. `authorize_presets` in `session.rs` knows only a text for its target and asks through a callback, so it gets the binding of the Node and leaves out of the question what is covered. For `kleya launch` before the provider is contacted, there is no binding yet, and it gets the enrollment of the launch instead.
   - The second check runs after `owner.current` in `run_space_creds`, because that can take long, and before `run-credentials`. It is left out for a secret about which a person has answered the question. Both checks are the same function, also for `kleya launch`.
   - The question uses `ask_within` in `dispatch.rs`.
   - `skills/using-kleya/SKILL.md` has the four commands that replace a Node, and says that an agent which gets `10` here asks its operator, and never answers the question or writes the file itself.
10. **Required presets.** After 8. `Config`, its loader and `docs/configuration.md`, and the two commands that enter a workspace.

The limits are in `limits.rs` of `kleya-core`, with compile-time assertions that each default is within its maximum.

### Tests

- Commit signing end to end with real Git in `kleya space exec` against a loopback daemon: `git commit`, `git verify-commit` and `kleya space verify-commit`. The present tests call the shim directly and so missed all three faults.
- A program started by a loopback `kleya-noded` runs `kleya cap list` and sees the capabilities as running.
- Author: each source, a `git` preset with only one of the two fields, and the hint.
- Attach: default mountpoint, earlier mountpoint, `--no-mount`, and a Space that is already mounted.
- `exec`: from the home directory, from inside the workspace, from another workspace, without a mount and without a program. `node harness --space` against loopback daemons prints the workspace as its directory and has the synced variables.
- Persisted credentials with two hosts: one that attaches later gets them; an expired packet, one with a wrong signature, an older one, one of an earlier key generation and a revoked one are ignored; one that was sent directly is kept; after `creds revoke` neither host has them, and a failed deletion is `74`.
- A stored secret with `--persist-s3` is refused, alone and beside another preset, and the object store sees no request.
- `node revoke` and `space revoke` name the secrets that the Node got, nothing if it got none, and say so if the list is not complete. The secret does not have to be stored any more.
- `--ttl-hours` 0, 1, 168 and 169, and one longer than the expiry of the source.
- `node harness --space --preset`: the program has the secret of the run and not that of the Space, for `agent`, `git` and another name, and never two variables of `agent`.
- Bootstrap: an existing `~/.claude.json` keeps its fields, and a Codex installer that fails leaves a ready Node.
- `creds store`: a value of 0, 1, 8,192 and 8,193 characters, with a space and with a line feed; stdin and terminal; mode of the file; replacing and removing; refusal on a Node; 64 and 65 secrets; the same value twice gives two fingerprints; a Keychain value that does not match its file.
- Names: 0, 1, 32 and 33 characters, a digit or hyphen at the start, upper case, `/` and `..`, each preset. `agent` without and with `--variable`, another name without it, `mcp-docs` like any other name.
- Variables, with one table for `kleya`, `kleya-noded` and `kleya-spaced`: 128 and 129 characters, each ending with and without a character before it, each prefix, each of the five full names, `ANTHROPIC_BASE_URL`, `SENTRY_DSN`, `MY_DATABASE_URL` and `DATABASE_URL_2` (all four refused), the seven of the presets under their own and under another name, and each name in the decision on variables below. A packet with one bad variable is refused as a whole. `--preset npm=<marker value>`, `--variable <marker value>` and `creds store <marker value>` print no part of the marker.
- Sources: plugin, binding and stored secret for one name in each combination; `KLEYA_SESSION_PROVIDER` before all of them; a plugin grant for a name with two values.
- `--preset` on each of the six commands, with a program that prints its variables: only the programs of that command have the value, and not a second command, another session or the daemon. Job steps and script; `launch` with a job, a shell, both and neither; a local adapter passes the options on and sends nothing.
- All or nothing: the second of three secrets is missing, has ended, is refused, is over the packet limit. No program starts, nothing is sent, the list has no entry, and the message names the secret and a command that works as printed. The same variable twice, `agent` beside `codex`, 16 and 17 names, one name with two variables, `aws=X_TOKEN`.
- `launch --preset`: a missing secret or consent contacts no provider; an approval that ends before the Node is ready leaves the Node, sends nothing and runs no job; `--dry-run` asks nothing.
- `required_presets`: the entry of the Space, of the workspace, an empty list, a `--preset` that replaces an entry, a secret that is missing. A `config.toml`, `library.toml` or JSON file with such a list in the workspace changes nothing, and with `--config` or `KLEYA_CONFIG` it is `2`, also with an approval in force. A job in the same launch does not get them.
- Credentials of a run: used once, for each of the four requests; a second request with the same identifier fails; wiped after 60 seconds with a paused clock; 16 and 17 packets; packets of 32,767, 32,768 and 32,769 bytes; an identifier in use; no request returns a value. A `kleya-noded` of another revision gets no packet, and the exit is `74`. A marker value is searched in the state directory, the logs, the process list and all output.
- The Node that gets a secret: while the question waits, the name goes to another Node, and the binding is revoked, or removed and enrolled again. The first still sends to the Node that was asked about, and the others send nothing.
- Files in `creds/`: link, other owner, mode `0644`, damaged; `store` and `remove` work with each. A link in place of the directory refuses all commands.
- Deliveries: an entry for a program and one for a copy, with an approval and after a question, and none after a refusal. A list that cannot be written is `74`, and nothing is sent. Sixteen processes at once leave sixteen whole entries. A line cut in half and a line of another format: the next delivery is sent and readable, and `status` and `node revoke` say that the list is not complete. A link, another mode and a file at the limit send nothing, and the printed `mv` helps in each case and keeps the entries in `status`. A delivery that fails after the entry keeps it. The list survives `approve --end`, `store`, `remove`, `node revoke` and `terminate`.
- `creds status`: order, repeated deliveries in one line with the latest end of a copy, a name that is not stored, a Node name with control characters, JSON against the schema, a damaged file of each kind, and no call to the Keychain.
- Approval, with a paused clock and a pseudo terminal:
  - `--hours` 0, 1, 168 and 169, the default, and with `--end`.
  - Giving, for one name and for two: yes, no, an empty line, no answer for 60 seconds, input typed before the question, stdin or stderr not a terminal, no name, a name that is not stored, a secret that is stored again while the question waits (the approval then covers nothing), a plugin or binding for the name, and on a Node. A no keeps the earlier approval. `--help` of `approve` has no option that answers, and no variable or configuration key does.
  - Covered: each of the six commands and `space creds sync --node` send without a question, with and without a terminal, and write the line. Two at once both send. The same secret under another variable is covered.
  - Not covered, each with its reason and `10` without a terminal, and with a question on one: no approval, at and after the end (and covered one second before), another secret than the approved one, another value, a Node enrolled by hand, one that was launched, revoked, removed and enrolled by hand, one launched with `--enrollment fingerprint`, a pending launch that was enrolled by hand at another endpoint, `--ttl-hours` 25 (and covered with 24), `aws` beside an approved secret, and the own machine. A revoked Node is `2`, and one without a binding `3`.
  - Between the two checks: the approval runs out, is ended, and its secret is replaced. Nothing is sent.
  - Clock: one second before the approval was given, and at that second.
  - The file: the cases above, a time of 169 hours and one of 0; each counts as no approval, and `--end` works with each. A damaged one of `npm` does not stop `agent`.
  - `creds store` and `creds remove` end the approval of their name and of no other, also if the same value is stored again. The marker value is in neither the file nor any output.
- Replacing a lost Node against loopback daemons without a terminal: the four commands under [What the user does](#what-the-user-does), with a first Node that is killed while it holds the workspace.
- `docs/e2e-aws.md` gets the commands for a new Node and for a replacement as manual steps, with `claude -p` and `codex --version`.

---

## Merge plan

- **Order here:** 4 needs 1, 8 needs 6 and for a Space 4, 9 needs 6 and 8, and 10 needs 8. The first five make agents usable with `kleya space creds sync` and a plugin.
- **Order of the five change specs from v0.1.0-rc.8.** They stay separate, because each can be built and merged alone. The most useful parts come first:
  1. The branch `fix/first-boot-readiness`, then [launch progress](2026-12-26-launch_progress.md) without the hint of `kleya list`.
  2. Pull requests 1 to 4 here: finding the daemon, signing, author, workspace.
  3. The profile and the quiet log of [Space commands](2026-12-26-space_command_output.md), and `import` and checkout with Git of [Repositories in a Space](2026-12-26-space_repository.md).
  4. Pull requests 5, 6, 8, 9 and 10 here: harnesses, and secrets for programs.
  5. The rest: [macOS files](2026-12-26-macos_mount_files.md), `ws list`, checkout with `jj`, the hint of `kleya list`, and pull request 7 here. Each can wait or be dropped without harm to the others.
- **Existing Nodes** keep the `kleya` with which they were launched, because `kleya node update` replaces only the daemons. A Node from before pull request 4 refuses the new options of `exec` and has to be replaced. For pull request 8, `kleya node update` is enough without a Space; with one, `exec` on the Node needs `--own-variable`. Every command to a Node already requires `kleyad` and `kleya-noded` of the revision of `kleya`, so an older daemon is refused (`74`) and never gets a packet that it does not understand.
- **Approvals, the list and required presets change nothing on Nodes.** They concern `kleya` alone. `sync` needs no new `kleya-spaced` there: today's accepts the variables of stored secrets, and never learns their names.
- **Existing Spaces:** an author can be added as `author_template` in `~/.config/kleya/spaces/<name>.json`, and reaches a Node with the next attach.
- **Other change specs:** Library, Cache, Packages outside the mount and this one change step 5 of the orchestration page, the list of tools in the template or the paragraph **`exec`**. Library and [More AWS compute backends](2026-12-26-aws_compute_backends.md) also change the synopsis or the order of `kleya launch`. Whichever is merged later takes the merged text as its "Current text" and adds its own part. [Spaces without a mount](2026-12-26-space_without_mount.md) uses `--no-mount` from here. [Packages outside the mount](2026-12-26-packages_outside_the_mount.md) and [Cache](2026-12-26-spaces_cache.md) let `exec` add variables with fixed names, whose values Kleya makes itself. They need no rule for names, so `is_allowed_exec_env_key` has no use left once credentials have the stricter rule, and is removed. [Repositories in a Space](2026-12-26-space_repository.md) needs pull request 1 to be used on a Node.
- **What Library needs from here:** pull request 6 for stored secrets, 8 for the control socket and 9 for approvals. It sets only variables that begin with `KLEYA_MCP_`, which no secret of this document can have. Nothing here depends on Library.

---

## Assumptions and open questions

**Assumptions**

- `claude setup-token` gives a token that is valid for one year, works with a subscription, and is read from `CLAUDE_CODE_OAUTH_TOKEN`, as the documentation of Claude Code says. It is not read with `--bare`.
- `hasCompletedOnboarding` is not documented. If a later version ignores it, the interactive program shows its login screen again, and `claude -p` still works.
- `codex exec` reads `CODEX_API_KEY`, as its [documentation](https://learn.chatgpt.com/docs/non-interactive-mode) says. The interactive Codex is not named there. It needs `codex login --device-auth` on the Node, which is in beta and stores a login in `~/.codex/auth.json` there.
- The installer of Codex puts the program into `~/.local/bin`. Checked with Codex 0.180.0 on Amazon Linux 2023 for pull request 5.
- The login Keychain of macOS stays unlocked while the screen is locked or the operator is away, and gives an item to the `kleya` that stored it without a question. Pull request 9 checks this on a Mac, also after an update of `kleya`.

**Decisions**

- *How a program gets a secret.* **For the programs of one command, from the operator's machine, in memory, as an environment variable.** A file on the Node would outlive the work and would be in every image or backup of the disk. The programs in question read a variable.
- *One mechanism for every secret.* **A name, a value and a variable.** The login of an agent, a registry token and the key of an MCP server differ only in who reads them. `agent` keeps a default variable and a check that catches a wrong one.
- *One variable for each name.* **Two values are two names.** A fingerprint, an approval, a line in the list and another variable for one use then all mean one value.
- *Two logins.* **Two names, and one for each program.** `agent` and, for example, `codex` are stored side by side. The refusal of two login variables looks at the variables and not at the names, so no name gets around it.
- *Names of presets.* **Reserved, and no prefix for MCP servers.** A stored `github` would leave open whether the verified login or the pasted token is meant. A prefix such as `mcp-` would say nothing that the use does not say.
- *A plugin or binding for the same name.* **It comes first, as for `agent`.** It gives something that expires, and that is better than a permanent value. An approval does not cover it, so installing a plugin cannot send something else under it.
- *Which variables.* **A rule for the ending, not only a list of refused names.** Variables that take over a program are too many to list, and each new tool adds some: `BASH_ENV`, `EDITOR`, `PAGER`, `LESSOPEN`, `PYTHONSTARTUP`, `PYTHONPATH`, `PERL5OPT`, `RUBYOPT`, `JAVA_TOOL_OPTIONS`, `NODE_OPTIONS`, `RUSTC_WRAPPER`, `MAKEFLAGS`, `GLIBC_TUNABLES`, `NPM_CONFIG_REGISTRY`, `HTTPS_PROXY`, `NODE_EXTRA_CA_CERTS`, `ANTHROPIC_BASE_URL`, `RESTIC_PASSWORD_COMMAND`. The list in `kleya-spaced` has only the first of these. None ends like the name of a secret. The six prefixes are those of that list, and refuse also `GIT_SSL_KEY`, the name of a file. The cost is that a secret with another name needs `NAME=VARIABLE` or a program that reads one of these.
- *Five full names beside the endings.* **`DATABASE_URL`, `MONGODB_URI`, `MYSQL_PWD`, `POSTGRES_URL` and `REDIS_URL`.** `DATABASE_URL` is one of the most common secrets. The rule for this list: the value is only a password, or an address that has its own login in it. A program sends no other secret to such an address, and starts nothing because of it. `ANTHROPIC_BASE_URL` breaks the rule, because the login in another variable goes where it points. So do `HTTPS_PROXY` and `SENTRY_DSN`, which send other data of the program elsewhere, and `DOCKER_AUTH_CONFIG`, which can name a program to start. Therefore names are added one by one, and `_URL` is never an ending.
- *What the check on the Node is for.* **Mistakes and later versions of `kleya`.** Another program of the same user on the Node can reach the control socket, but it can change the programs there directly.
- *One option.* **`--preset` on every command that starts a program on a Node, with one meaning.** `kleya space exec` runs beside its program, so nothing has to be sent, and `kleya space creds sync` serves it, on the operator's machine too.
- *At a launch.* **For its job and shell, with the check before the launch.** A job of a launch has no other way to a secret than a second command, and a missing approval shows before a Node costs money.
- *All or nothing.* **One refused or missing secret stops the command.** A program that starts without its registry token fails later and less clearly. Asking for each secret alone would invite an answer that leads there.
- *Where a requirement is declared.* **Only in the operator's configuration.** A list in a repository could at most lead to a question, and the operator can put the same line into the configuration after reading it once. The configuration has the trust already: `bin_dir` in it names the programs that Kleya runs. A file that `--config` or `KLEYA_CONFIG` names can come from a repository, for example through a tool that sets variables for each directory, so the list is refused there. Such a file is still dangerous, because of `bin_dir`.
- *Not in the configuration of a Space.* **`config.toml`, not `spaces/<name>.json`.** The latter goes to Nodes with each attach, and they have no use for the names.
- *A token without a known expiry.* **Allowed if the operator stores it, with a clear question.** Subscriptions, registries and many APIs offer nothing shorter that works without a browser on the Node. Kleya limits how long it keeps its own copy and says that this does not end the secret.
- *A signature for a stored secret.* **None.** The signature protects against an item that somebody else put into a store. Here the operator pastes the value into `kleya`.
- *A fingerprint with a salt.* **New for each `store`.** Passwords can be short, and a plain digest in a log or in the output of `status` would let somebody try them. The cost is that the same value has another fingerprint after it is stored again, or on another machine.
- *Channel for the values.* **`kleya/core/1`, not the `Run` request.** All secrets that Kleya sends to a Node take this way.
- *Credentials for later Nodes.* **The packet in the bucket, which exists already, and only for credentials that end by themselves.** It is sealed with keys that only members have and signed by the root key. The host that attaches a Node could also send its own copy, but then a Node would depend on that host being up.
- *A stored secret in the bucket.* **Refused.** One Node with access to one workspace could read a token that is valid for a year or for ever, and neither revoking the Node nor deleting the packet would end it. New Nodes get it from the operator's machine instead, with an answer at the terminal or an approval.
- *A new Node without a person at the terminal.* **An approval, given once at the terminal and with an end.** An orchestrating agent cannot answer a question, so replacing a spot Node would otherwise wait for a person. The approval stays on the operator's machine and allows that machine to send. Nothing that a Node or a member of a Space can read allows a delivery.
- *Which secrets it covers.* **Those that it names.** One yes for all stored secrets, also for ones stored later, would say little about what a Node gets.
- *One file for each approval.* **Not one for all, and not a part of the file of the secret.** Ending an approval is deleting a file, and a damaged file concerns one secret. No command has to read a file, change it and write it back, so none needs a lock. The fingerprint ties the approval to the secret, so `store` and `remove` do not have to touch it.
- *Which Nodes it covers.* **All that this machine launched, also before the approval, but none that was enrolled by hand.** The operator asked for new Nodes. Under that reading, a new approval after 12 hours would leave out the Nodes of the night before, on which the agents still work and each start of a program needs the login again. A binding also has no time of its launch. The question says that earlier Nodes are included. A machine that was enrolled by hand is not replaced by an agent, and may have other users.
- *How a launched Node is recognized.* **By the enrollment `secret`, not by the name of the provider.** `kleya node enroll` can pair another machine with the binding of a pending launch, which keeps its provider. The enrollment then becomes `fingerprint`.
- *Default of 12 hours.* **One working day or one night.** The longest time, 168 hours, is also that of a copy.
- *A list of deliveries, but no limit to the number of Nodes.* **The operator decided both.** The list answers which secret has to be ended at its issuer after a Node was lost. A number would stop an agent in the night that has done nothing wrong.
- *A list to which lines are added.* **Nothing in it is read, changed or dropped to send a secret.** So a damaged line does not stop an agent in the night, two deliveries at once need no lock, and no entry is lost to make room. `status` puts repeated deliveries together when it reads.
- *What happens if an entry cannot be written.* **Nothing is sent.** Otherwise the list would miss a Node. The cost is that a full disk or a file with wrong rights stops an agent in the night. One command, which the message prints, repairs the second and keeps the old entries.
- *Copies under an approval.* **At most 24 hours.** One day after the end of the approval, no daemon holds a copy any more that was sent without a question.
- *No limit to one Space.* **Left out.** Whoever can run `kleya` can attach any Space of the operator to a Node, so the limit would hold back little, and a program outside of a Space needs none.
- *Name of the command that ends an approval.* **`approve --end`, not `revoke`.** `revoke` would sound as if the secret ended.
- *Exit code.* **`10` for every missing approval.** It is the code of a consent that cannot be had, and the operator does the same in each case. The reason is on stderr.
- *Clock.* **The time of day, and no use before the time of the approval.** That catches a clock that lost its time, and needs no limit of its own. A clock that counts from the start of the machine cannot be set back, but it begins again with each restart and is read differently on each system. Whoever can set the clock on purpose can mostly change the file too.
- *Watching a session.* **No, as today.** The mount refuses writes when the workspace is lost. An agent that is stopped at each loss of the network loses more than that protects.
- *Where `exec` starts.* **In the workspace, without an option.** The workspace is what `--ws` names. Whoever is in one of its directories stays there.
- *`kleya` in an SSH session on a Node.* **Not covered.** SSH is off by default, and `systemd` gives such a session an `XDG_RUNTIME_DIR` of its own. There `KLEYA_RUNTIME_DIR=/run/kleya` is needed, which `docs/troubleshooting.md` says.
- *Settings for harnesses.* **None.** Claude Code and Codex are installed like the other tools of the template.
- *Path of the signing program.* **The running `kleya`.** A wrapper script or link would be one more file to install, update and trust on each system.

**Open questions**

- *An approval in advance for credentials that are issued anew and expire, such as `aws` and `github` from their own sources?* Each issue gives another value, so the approval would have to follow the account and role and not a fingerprint. **Recommendation:** a change of its own, once somebody needs it. Until then `kleya space creds sync --persist-s3` brings them to later Nodes, or a token with a small scope is stored under another name.
- *Secrets as files?* Some programs read only a file: `GOOGLE_APPLICATION_CREDENTIALS` and `KUBECONFIG` name one, SSH keys and client certificates have several lines, and Docker reads its `config.json`. `npm` needs an `.npmrc`, but that can refer to a variable. **Recommendation:** wait for a case that cannot be solved with a variable. The design then has to say who deletes the file when `kleya-noded` stops in between.
- *Approvals for Nodes on Fargate and MicroVMs?* [More AWS compute backends](2026-12-26-aws_compute_backends.md) enrolls these without a person, but `HostBinding` then says `fingerprint`, as for a machine that was enrolled by hand. An approval therefore does not cover them, and each delivery asks. **Recommendation:** keep it so until those backends are built, and let them store in `HostBinding` that the fingerprint came from the provider. The approval can then accept that too.
- *Only Nodes that are launched after the approval?* The operator's words were "new Nodes", and the approval also covers earlier ones that this machine launched. **Recommendation:** keep it, for the reason in the decision above. The other way needs the time of the launch in `HostBinding`.
- *Taking over the workspace of a lost Node with `kleya launch`?* Today that needs two more commands and the Space mounted on the own machine. **Recommendation:** add `--takeover` to `kleya launch --space` and `kleya node harness --space` in a change of its own, since it also concerns `kleya space attach` and edits that the old Node has not stored.
- *Approvals for an orchestrator that runs on a Node?* Secrets are not stored there, so such an agent cannot give them to further Nodes through Kleya, and needs `kleya` on the operator's machine for that. **Recommendation:** leave it so. The alternative is a Node that hands on a secret which it cannot end.
- *Signatures of `jj` commits.* The canonical pages say that `exec` configures `jj` to sign through `JJ_CONFIG`. No code does, and this change removes the claim. Step J3 of [`jj_first_class`](merged/2026-12-27-jj_first_class.md) has since built it. **Recommendation:** a change of its own that first finds out how to add settings without replacing those of the user.
