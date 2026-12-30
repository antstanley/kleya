# Change: One login for each harness

**Status:** Accepted · **Date:** 2026-12-30 · **Owner:** kleya maintainers · **Target:** [`11-credentials-and-sso.md`](../11-credentials-and-sso.md), cli, nodes, spaces, `kleya`, `kleya-noded`, `kleya-spaced`

An operator will store one login for each harness, under the name of the harness: `kleya creds store codex`. `kleya node harness dev -- codex …` then gives Codex its login without `--preset`, after the same question or approval as today. A program will be able to have the logins of several harnesses, so that an agent on a Node can start others there. The name `agent`, which stood for the login of whichever agent, goes.

This is the third of three documents, after [Choose the harnesses and tools of a Node](2026-12-30-node_harnesses.md) and [Languages and terminal tools](2026-12-30-node_tools.md). It needs neither of them, except for the lines that a launch prints.

---

## Motivation

A Node can soon have seven harnesses, but the rules for logins come from a time with one. `agent` has one value. The login of a second harness needs a name of its own and a variable that the operator has to know. And a program can never have two logins: Kleya refuses `--preset agent --preset codex`, also for a Space. An agent that hands work to another harness on its Node therefore cannot do so.

The owner asked for "token/auth sharing for the harnesses and the orchestrator and the Nodes". The owner has confirmed this reading:

| Who | What they get |
|---|---|
| The harnesses | Each gets its own login by itself, whether a person, a script or a task that goes on without the caller starts it with `kleya node harness` |
| The orchestrator | *On the operator's machine*, an agent that runs `kleya` uses the logins that the operator has stored and approved, with nobody at the terminal. *On a Node*, a harness that starts other harnesses gets their logins too, if the operator names them |
| The Nodes | The operator sets up a login once, on their own machine. Every Node that has the harness can use it, without anybody signing in there. A Node cannot pass it on through Kleya |

---

## Affected spec pages

| Page | Change |
|---|---|
| [`11-credentials-and-sso.md`](../11-credentials-and-sso.md) | Logins of harnesses, two logins, `agent` goes |
| [`02-cli-surface.md`](../02-cli-surface.md) | `--no-login` |
| [`06-launch-and-connect.md`](../06-launch-and-connect.md) | What a launch says about logins |
| [`nodes/specs/01-protocol-and-readiness.md`](../nodes/specs/01-protocol-and-readiness.md) | Which packets are refused |
| [`nodes/specs/03-process-io-and-terminals.md`](../nodes/specs/03-process-io-and-terminals.md) | Environment of programs |
| [`spaces/specs/04-mesh-and-credentials.md`](../spaces/specs/04-mesh-and-credentials.md) | The list of presets |
| [`spaces/specs/06-ipc-and-daemon.md`](../spaces/specs/06-ipc-and-daemon.md) | `exec` and `--own-variable` |

User documentation in the same delivery: [`docs/credentials.md`](../../docs/credentials.md) with a section for each harness, [`docs/getting-started.md`](../../docs/getting-started.md), [`docs/nodes.md`](../../docs/nodes.md), [`docs/spaces.md`](../../docs/spaces.md), [`docs/library.md`](../../docs/library.md), [`docs/configuration.md`](../../docs/configuration.md) (an example of a binding), [`docs/cli-reference.md`](../../docs/cli-reference.md), [`docs/e2e-aws.md`](../../docs/e2e-aws.md), and [`skills/using-kleya/SKILL.md`](../../skills/using-kleya/SKILL.md) with its evals. All of them name `agent`. Entries of the changelog stay as they are.

---

## Proposed changes

### `.specs/11-credentials-and-sso.md` → Logins of harnesses (Add, after "Secrets for programs")

> ## Logins of harnesses
>
> The name of a [harness](2026-12-30-node_harnesses.md#proposed-changes) is also the name of its login. It is a [stored secret](../11-credentials-and-sso.md#stored-secrets) like any other, with a variable that Kleya knows:
>
> ```text
> claude setup-token               # on your own machine; prints a token
> kleya creds store claude-code    # paste it
> kleya creds approve claude-code codex --hours 24
> kleya node harness dev -- claude -p "…"
> ```
>
> | Name | Without `--variable` | Also allowed | Where the operator gets it |
> |---|---|---|---|
> | `claude-code` | `CLAUDE_CODE_OAUTH_TOKEN` | `ANTHROPIC_API_KEY` | `claude setup-token`, for a subscription. The key: Claude Console |
> | `codex` | `CODEX_API_KEY` | `CODEX_ACCESS_TOKEN`, `OPENAI_API_KEY` | OpenAI Platform. The access token: settings of a ChatGPT Business or Enterprise workspace |
> | `grok` | `XAI_API_KEY` | | xAI Console |
> | `kiro` | `KIRO_API_KEY` | | Kiro's website, with a paid plan |
> | `antigravity` | `GEMINI_API_KEY` | | Google AI Studio. Read only with `"modelProvider": "gemini"` in the settings of Antigravity |
> | `opencode`, `omp` | None, `--variable` is needed | Each that a [secret may have](../11-credentials-and-sso.md#stored-secrets) | From the provider of the model |
>
> Another variable under one of the first five names is refused (`2`), because it is mostly a mistake.
>
> **By itself.** `kleya node harness HANDLE -- PROGRAM` behaves as if `--preset NAME` had been given, if `PROGRAM` is the program of a harness and a source for its login exists: the plugin `kleya-auth-<name>`, a binding, or a stored secret. That holds with `--pty`, with `--space`, and for a program with a path in front. It does not hold for a harness behind another program, such as `env` or `bash -c`. The login is sent by the same rules as every secret: with an [approval](../11-credentials-and-sso.md#approval-in-advance) and a line on stderr, or after a question. Without a terminal and without an approval, nothing starts (`10`), and the message names `kleya creds approve` and `--no-login`.
>
> - **Without a stored login**, the harness starts all the same, and stderr says `no login for codex is stored here; it uses what it finds on the Node. Store one with: kleya creds store codex`.
> - **`--no-login`** sends none, for a harness in which somebody has signed in on the Node. For a program that is no harness, it changes nothing.
> - **With `KLEYA_SESSION_PROVIDER`**, nothing is sent by itself. That program claims to serve every name, so Kleya cannot tell whether it has this login. stderr says so and names `--preset codex`.
> - **A `--preset` of the same harness**, with the same variable, or with a variable of its group (see below) takes the place of its own login.
> - **Nothing else gets a login by itself.** `kleya node exec`, `kleya node apply`, `kleya node terminal`, `kleya connect` and the shell of a launch can start any program, so they get what `--preset` names: `kleya connect dev --preset claude-code`.
>
> **Several logins.** A program can have the logins of several harnesses. An operator who wants an agent to start others names theirs:
>
> ```text
> kleya node harness dev --preset codex -- claude -p "… let codex review it"
> kleya space creds sync work --preset claude-code --preset codex --node dev
> ```
>
> Claude Code gets its own login by itself and that of Codex by name, and hands both to everything that it starts. In a Space, every program that is started there gets both.
>
> **Two logins for one harness** are refused (`2`), whichever names they have, because the vendor and not the operator would decide which one counts and who pays. There are two groups, and a program has at most one variable of each:
>
> | Group | Why |
> |---|---|
> | `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` | Claude Code takes the key and leaves the subscription unused |
> | `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, `OPENAI_API_KEY` | Different accounts |
>
> OpenCode with an Anthropic key and Claude Code with a subscription therefore cannot share one program. They run in two commands.
>
> **What is never copied.** A file with a login that a harness renews by itself, such as `~/.codex/auth.json`, `~/.grok/auth.json`, `~/.claude/.credentials.json` or the storage of Kiro. The harness replaces the token in it from time to time, and a copy on another machine can then stop working. Kleya reads none of these files. Where only such a login exists, the operator signs in on the Node, once for each Node: `codex login --device-auth`, `grok login --device-auth`, `kiro-cli login --use-device-flow` or `agy login --no-browser` in `kleya connect`. That login stays on the disk of the Node until the Node ends.
>
> **Only the operator's machine sends logins.** `kleya creds store` is refused on a Node, so an agent there has no stored login that it could send to another Node. Approvals, the list of deliveries and the end of a login would otherwise say only half of the truth. An agent that starts work on several Nodes runs on the operator's machine.
>
> **What separates harnesses on a Node.** Not much. A harness that starts by itself has only its own login in its environment, so it does not print or use another by accident. Everything that it starts, such as a build script of the repository, inherits that login. And all programs on a Node run as the same user, and each can read the environment of the others. Who must not see a login must not run on that Node.

### `.specs/11-credentials-and-sso.md` → table of presets (Remove)

Current text:

> | agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` or `OPENAI_API_KEY` |

### `.specs/11-credentials-and-sso.md` → Built-in sources (Modify)

Current text:

> | `stored` | agent, and every name that is not a preset |

Becomes:

> | `stored` | Every name that is not a preset, also that of a harness |

In the rows of `op`, `macos-keychain` and `windows-credential-manager`, `agent` goes from the list of presets.

### `.specs/11-credentials-and-sso.md` → Built-in sources (Modify)

Current text:

> `op` and `macos-keychain` also serve every name that is not a preset, with the identity rules of `agent`.

Becomes:

> `op` and `macos-keychain` also serve every name that is not a preset. Its identity is the name of the item.

### `.specs/11-credentials-and-sso.md` → Stored secrets (Modify)

Current text:

> `agent` takes only a variable of its preset, and `CLAUDE_CODE_OAUTH_TOKEN` without `--variable`, the token that `claude setup-token` prints. Every other name needs `--variable`, and the error has a complete command as an example, with the name in upper case and `_TOKEN`: `kleya creds store npm --variable NPM_TOKEN`. No other name or prefix has a meaning.

Becomes:

> The name of a harness stands for [its login](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs) and mostly needs no `--variable`. Every other name needs one, and the error has a complete command as an example, with the name in upper case and `_TOKEN`: `kleya creds store npm --variable NPM_TOKEN`. No other name or prefix has a meaning.

### `.specs/11-credentials-and-sso.md` → Stored secrets (Modify)

Current text:

> A service that needs two secrets gets two names, and so do two logins: `kleya creds store codex --variable CODEX_API_KEY` stands beside `agent`.

Becomes:

> A service that needs two secrets gets two names, and so do two logins for one harness, such as `claude-code` and `claude-work`.

### `.specs/11-credentials-and-sso.md` → Secrets for programs (Modify)

Current text:

> If it is a variable of the `agent` preset, the others of that preset are removed, wherever they come from.

Becomes:

> If it is in a [group of logins](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs), the others of that group are removed, wherever they come from.

### `.specs/11-credentials-and-sso.md` → Secrets for programs (Modify)

Current text:

> Two secrets for the same variable are refused (`2`), and so are two variables of the `agent` preset, whichever names they have. A program thus gets one login, which the operator chooses: `--preset agent -- claude` or `--preset codex -- codex exec`.

Becomes:

> Two secrets for the same variable are refused (`2`), and so are two variables of one [group of logins](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs), whichever names they have.

The examples on this page that show `agent` as the name of a secret show `claude-code` instead.

### `.specs/11-credentials-and-sso.md` → Limits and exit codes of stored secrets (Modify)

Current text:

> two secrets for one variable or two logins;

Becomes:

> two secrets for one variable or two logins for one harness;

### `.specs/02-cli-surface.md` → `kleya node` and `kleya space` (Modify)

Current text:

>   kleya node harness HANDLE [--preset NAME[=VARIABLE]]... [--pty] [--space SPACE ...] -- ARGV...

Becomes:

>   kleya node harness HANDLE [--no-login] [--preset NAME[=VARIABLE]]... [--pty] [--space SPACE ...] -- ARGV...

### `.specs/06-launch-and-connect.md` → Launch ↔ connect chaining (Add, after the paragraph on `--preset`)

> **Logins of the harnesses.** For each harness that the launch installs, `kleya` looks whether a [login](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs) is stored and approved. If not, stderr says so before the provider is contacted, also with `--dry-run`, and the launch goes on:
>
> ```text
> codex: no login is stored here. Before you start it, run: kleya creds store codex
> kiro: the login is not approved, so Kleya will ask at a terminal. To allow it: kleya creds approve kiro
> ```
>
> Naming a harness sends no login. The job and the shell of the launch get what `--preset` names.

### `.specs/nodes/specs/01-protocol-and-readiness.md` → Control socket (Modify)

Current text:

> with two variables of the `agent` preset,

Becomes:

> with two variables of one [group of logins](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs),

### `.specs/nodes/specs/03-process-io-and-terminals.md` → Environment of programs (Modify)

Current text:

> If they have a variable of the `agent` preset, the other variables of that preset are removed, so that a program never has two logins |

Becomes:

> If they have a variable of a [group of logins](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs), the other variables of that group are removed, so that no harness has two logins |

### `.specs/spaces/specs/04-mesh-and-credentials.md` → Responsibilities (Modify)

Current text:

> credential presets (`github`, `agent`, `aws`, `gcp`, `azure`, `cloudflare`, `git`)

Becomes:

> credential presets (`github`, `aws`, `gcp`, `azure`, `cloudflare`, `git`), logins of harnesses, other stored secrets

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> if it has one of the `agent` preset, the others of that preset are removed, so that a program never has two logins.

Becomes:

> if it has one of a [group of logins](#specs11-credentials-and-ssomd--logins-of-harnesses-add-after-secrets-for-programs), the others of that group are removed, so that no harness has two logins.

### `.specs/spaces/specs/06-ipc-and-daemon.md` → `kleya space` command mapping (Modify)

Current text:

> If one is of the `agent` preset, it leaves out all of that preset from the packet.

Becomes:

> If one is of a group of logins, it leaves out all of that group from the packet.

---

## Type changes

In [`nodes/specs/canonical-types.schema.json`](../nodes/specs/canonical-types.schema.json), the credential of a Library server refuses the seven names of harnesses in place of `agent`, because the login of a harness is not meant for a server:

```json
{
  "$defs": {
    "ServerCredentialName": {
      "description": "The value of `credential`, which stands inline in the schema.",
      "allOf": [
        {"$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SecretName"},
        {"not": {"enum": [
          "antigravity", "claude-code", "codex", "git", "grok", "kiro", "omp", "opencode"
        ]}}
      ]
    }
  }
}
```

`SessionPacket`, `SecretApproval`, `CredsStatus` and the exit codes stay as they are.

---

## Implementation notes

### After the update

Once, on their own machine, the operator runs `kleya creds store claude-code`, `kleya creds approve claude-code` and `kleya creds remove agent`, and writes `claude-code` where a script has `agent`. A secret that is still stored as `agent` is an ordinary one: `--preset agent` goes on working with it, but no harness gets it by itself.

A script that starts a harness without `--preset` can now end with `10`, if a login is stored and not approved. Until now, the harness started without it. `kleya creds approve` or `--no-login` helps, and the release notes say so.

### What each vendor offers

Read on 2026-12-30. No login was used or tried for this document.

| Harness | Login for a Node | Valid | Limits, and what is not known |
|---|---|---|---|
| Claude Code | [`claude setup-token`](https://code.claude.com/docs/en/authentication), made for scripts and machines without a browser. Pro, Max, Ultra, Team or Enterprise | One year | Not for `--bare`. Whether several machines may use one token at once is not stated. See the decisions |
| | `ANTHROPIC_API_KEY`, paid by use | Until it is deleted | The first interactive start asks once whether to use it |
| Codex | [`CODEX_API_KEY`](https://learn.chatgpt.com/docs/non-interactive-mode), paid by use | Until it is deleted | Documented for `codex exec`, `codex review`, the TypeScript SDK and `codex exec-server --remote`, not for the interactive program. The page asks to "make sure no untrusted code runs in the same process environment" |
| | [`CODEX_ACCESS_TOKEN`](https://learn.chatgpt.com/docs/enterprise/access-tokens.md), for a subscription | At least one day, chosen by the operator. The page suggests 7 to 90 days | Only ChatGPT Business and Enterprise. "Use access tokens only on trusted runners" |
| | `codex login --device-auth` on the Node, a beta | Renews itself | The vendor says of `auth.json`: ["Do not share the same file across concurrent jobs or multiple machines"](https://learn.chatgpt.com/docs/auth/ci-cd-auth.md) |
| Grok Build | [`XAI_API_KEY`](https://docs.grok.com/build/enterprise), paid by use | Until it is deleted | A sign-in on the Node wins over the key |
| Kiro | [`KIRO_API_KEY`](https://kiro.dev/docs/getting-started/authentication.md), for a paid subscription | Until it is deleted | Only with `--no-interactive`. A sign-in on the Node wins over the key. An administrator may have to allow it |
| Antigravity | [`GEMINI_API_KEY`](https://antigravity.google/docs/install.md), paid by use | Until it is deleted | Needs the setting above. With the setting and without a key it does not start. A Google plan only with `agy login --no-browser` on the Node |
| OpenCode | The [key of a provider](https://opencode.ai/docs/cli/providers/) | As the provider says | An account saved on the Node wins. A running background service keeps its old environment |
| OMP | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and others | As the provider says | The README lists the providers. Which variable each reads was not verified |

An operator with a ChatGPT Plus or Pro subscription therefore has no login for Codex that Kleya can send. The documentation says so in its first lines on Codex.

### Entry points

- `HarnessId` moves to `kleya-core`, as the [first document](2026-12-30-node_harnesses.md#entry-points) describes, because `secrets.rs` is there and `node-core` depends on it. The program names move with it. Whichever document comes first does this.
- [`secrets.rs`](../../crates/kleya-core/src/secrets.rs): `AGENT_PRESET` and `AGENT_VARIABLES` become a table of harnesses with their variables, and the two groups. `check_for_run` and `other_logins` in [`packet.rs`](../../crates/kleya-core/src/secrets/packet.rs) look at groups.
- [`session.rs`](../../crates/kleya-cli/src/session.rs), [`plan.rs`](../../crates/kleya-cli/src/session/plan.rs) and [`creds.rs`](../../crates/kleya-cli/src/creds.rs): `agent` goes, and the login of a harness is one more entry of the plan. `find_source` in `plan.rs` says whether there is a source. The login check of `Taken::add` looks at groups. Everything after that, such as the question, the approval and the delivery, stays as it is.
- [`enter.rs`](../../crates/kleya-cli/src/space/enter.rs): `keep_own` with groups.
- [`sources.rs`](../../crates/kleya-core/src/sources.rs): `valid_identity` and `compatible` lose their case for `agent`.
- [`server.rs`](../../crates/node-core/src/library/server.rs) of `node-core` refuses the names of harnesses as credentials of a server.
- [`kleya-session.ps1`](../../tools/windows-session/kleya-session.ps1), the signed helper on Windows, accepts only the names of presets. It is not changed: a login of a harness is stored with `kleya creds store` there too. The helper goes on accepting `agent`, which nothing asks for any more.

### Pull requests

1. **Groups in place of one login**, in `kleya`, `kleya-noded` and `kleya-spaced`. Several logins for one program and one Space work.
2. **Names of harnesses**, with their variables. `agent` goes, in the code, all documents and the skill.
3. **The login by itself**, and `--no-login`. The lines of a launch come with this one or with pull request 4 of the [first document](2026-12-30-node_harnesses.md#pull-requests), whichever is later.

Each can be released alone. After the first one, `agent` still works, and after the second one, each login has its name but needs `--preset`.

### Tests

- Each harness: stored without and with `--variable`, with a wrong one, and `opencode` without one.
- Pairs: two variables of one group from two names, from a name and its own login, from the command and the Space, from the machine document and the command. One variable of each group together.
- `kleya node harness`: stored and approved; stored without an approval, with and without a terminal; not stored; `--no-login`; `--preset` of the same harness; `--preset` of another name with the same variable; `KLEYA_SESSION_PROVIDER` with and without `--preset`; a plugin and a binding; `/home/…/bin/codex`; a program that only begins with `codex`; `--space` with a packet that has another login of the group. With `kleya node exec -- codex`, nothing is sent.
- A delivery by itself is in `kleya creds status` like any other, and its value is in no output, argument, log or file.
- Launch: the lines for a login that is stored, approved, missing or ended, with `--dry-run`, and nothing is sent.
- A Library server that names `codex` as its credential is refused.
- By hand on a Node, with the operator's logins: each harness for which one exists, and Claude Code that starts Codex.

---

## Merge plan

1. Apply each block to its page. The links to "Logins of harnesses" then lead to the section on that page.
2. Replace the inline value of `credential` in the schema.
3. Set the status here to `Merged`, move this file to `merged/`, adjust its links, and move its entry in `.specs/README.md`.

What this means for other proposed changes:

- **[Start an agent on a Node in one step](2026-12-26-node_agents.md)** brought `agent`. Its decision "Two logins: two names, and one for each program" is replaced. An entry of its `required_presets`, which is not built yet, takes the place of a harness's own login if it is in the same group.
- **[Let agents go on without the caller](2026-12-26-node_agent_jobs.md)**: `kleya node harness --detach` gets the login by itself too, and needs an approval as described there. `kleya task resume` does not know the harness, so its login is named with `--preset`. Its examples with `agent` become `claude-code`.
- **[Attach a Library](merged/2026-12-26-node_library.md)** refuses `agent` and `git` as credentials of a server. The names of harnesses take the place of `agent`.
- **[Serve OMP and Kiro from a Library](2026-12-27-library_harnesses.md)** has `kleya creds store kiro --variable KIRO_API_KEY` as an example. It goes on working.

---

## Assumptions and open questions

**Assumptions**

- Vendors keep the variables in this document. A change of a name needs a release of Kleya, and until then `NAME=VARIABLE` in `--preset` helps.

**Decisions**

- *Sharing.* **One login for each harness, for people, commands, tasks and agents that start agents.** The owner asked for sharing between harnesses, orchestrator and Nodes.
- *The name of the harness.* **No second word for the same thing.** Who writes `--harness codex` can guess `creds store codex`.
- *The login by itself.* **Only for `kleya node harness`, and only for its own harness.** There, the command says which program will read it. In a shell or job, Kleya would have to send every login to everything.
- *Consent.* **As for every secret.** The harness that is named says what is meant, but a question or an approval still says yes.
- *A login that is not approved, with nobody at the terminal.* **Stop with `10`.** Starting without it would let an agent fail later, or use another account that it finds on the Node.
- *`agent`.* **It goes.** Two names for one login would each need an approval, and nobody would know which one counts.
- *Who sends logins.* **Only the machine of the operator.** The owner agreed. The orchestrator is an agent on that machine, or a harness on a Node that starts others there with the logins that the operator has named. An agent on one Node cannot send logins to other Nodes, because one Node could then hand every login to machines that the operator has not approved.
- *Several Nodes with one subscription.* **The documentation quotes the vendor and suggests an API key for many Nodes.** Anthropic's [page on legal questions](https://code.claude.com/docs/en/legal-and-compliance) says: "Advertised usage limits for Pro, Max, and Ultra plans assume ordinary, individual usage of Claude Code and the Agent SDK." The pages that were read do not say whether one token may be used on several machines at once.
- *`modelProvider` for Antigravity.* **Kleya does not write it.** With the setting, Antigravity does not start without a key, and signing in with a Google plan would no longer work.
- *The shell of a launch.* **It gets no login by itself.** Kleya would have to send every login to everything that runs there. `--preset` is one word for each.
- *Grok Build.* **Its login keeps a name, although Kleya [does not install it](2026-12-30-node_harnesses.md#assumptions-and-open-questions).** Who installs it on a Node gives it the login in the same way.

**Open questions**

- *May Kleya keep the token of a Claude subscription?* Anthropic's [page on legal questions](https://code.claude.com/docs/en/legal-and-compliance) says to developers of products: "developers may not collect, store, or intermediate Claude.ai credentials or session tokens — sign-in to a Claude account must complete through Anthropic's own flow." It also says that this does not "prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription". The [page on authentication](https://code.claude.com/docs/en/authentication) says of the token from `claude setup-token`: "set it as the `CLAUDE_CODE_OAUTH_TOKEN` environment variable wherever you want to authenticate". Neither page says whether a program on the operator's own machine that keeps this token and sets the variable is meant by the first sentence. Kleya does this already today, and no service of Kleya sees the token. *For now:* Kleya keeps it, and the documentation names `ANTHROPIC_API_KEY` as the other way. The owner asks Anthropic before the first stable release, since this is a question of law and not of design.
