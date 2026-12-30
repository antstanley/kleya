# Credentials Guide

Programs on a Node often need a login: your coding agent, GitHub, a package registry. This page shows how to give them one. Kleya sends nothing without your consent, and the login with which you start machines in AWS never goes to a Node.

There are two ways:

- **[Stored secrets](#stored-secrets)** for a token that works until somebody ends it, such as the one of `claude setup-token` or of npm. You paste it once on your own machine. This is what most people need.
- **[Session credentials](#credential-presets-and-allowed-environment-variables)** for a login that expires by itself, such as one of AWS or GitHub. Kleya takes it from the tool with which you have signed in (`aws sso login`, `gh auth login`, `gcloud auth login`, `az login` or `op signin`).

Name either of them with `--preset`: for [one program](#secrets-for-one-program), or for [all programs of a Space](#interactive-consent-and-syncing-into-spaces) on a machine. For the MCP servers of a Library there is [`kleya library creds sync`](library.md#send-credentials-to-a-node) for a Node, and on your own machine [`kleya library use`](library.md#credentials-on-this-machine) asks for each server. The program gets it as an environment variable. Before Kleya sends anything, it asks you at the terminal. For stored secrets, you can [agree in advance](#approving-secrets-in-advance).

## Stored secrets

Many services give you only a token that works until you or they end it: `claude setup-token`, a registry, the key of an MCP server. Store it once on your own machine, and Kleya can give it to a program on a Node.

```bash
claude setup-token                            # sign in in the browser and copy the token that it prints
kleya creds store agent                       # paste it; it is not shown
kleya creds store npm --variable NPM_TOKEN    # any other secret, under a name that you choose

# Give them to one program on a Node. It asks once
kleya node harness dev --pty --preset agent --preset npm -- claude

# Or bring them to a Node for all programs in the Space `work` there, for 24 hours
kleya space creds sync work --preset agent --preset npm --node dev
kleya node harness dev --pty --space work --ws agent-1 -- claude

kleya creds status                            # what is stored, and which Nodes got it
kleya creds remove npm
```

- **Type or pipe the value, never put it in the command.** Arguments are in the history of your shell and in the list of processes. In a script, use a pipe: `op read op://dev/npm/token | kleya creds store npm --variable NPM_TOKEN`. A value has 1 to 8,192 printable ASCII characters without spaces.
- **Names** have 1 to 32 lower-case letters, digits and `-`, a letter first. `agent` is stored as `CLAUDE_CODE_OAUTH_TOKEN`, or as another of its variables with `--variable`. Every other name needs `--variable`. The presets `aws`, `azure`, `cloudflare`, `gcp`, `git` and `github` have sources of their own. Store a permanent token for such a service under another name: `kleya creds store gh-bot --variable GH_TOKEN`.
- **Which commands.** `kleya node exec`, `harness`, `terminal`, `apply`, `kleya connect` and `kleya launch` take `--preset`, once for each secret or [session preset](#credential-presets-and-allowed-environment-variables). See [Secrets for one program](#secrets-for-one-program).
- **Another variable for one use:** `--preset npm=NODE_AUTH_TOKEN`.
- **One login for an agent.** Two secrets for the same variable are refused, and so are two of `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` and `OPENAI_API_KEY`.
- **All or nothing.** If one secret is missing or refused, none is sent and no program starts.
- **Where the value is.** On Linux in `~/.config/kleya/creds/secrets/<name>.json` (`0600`), **not encrypted**, so every program that runs as you can read it. On macOS in the Keychain, service `dev.kleya.creds`. macOS can ask before it gives the value to a new version of `kleya`. A Node refuses to store secrets.
- **How long the copy lives.** `kleya-spaced` wipes it after 24 hours, or after `--ttl-hours` (1 to 168). The secret itself goes on working. If you name an expiring preset in the same command, everything ends with that one.
- **Not with `--persist-s3`.** Every member of a Space can read what is in the bucket, so a stored secret is refused there.

### Secrets for one program

`--preset` gives a secret to the programs that this command starts, and to no other session:

```text
$ kleya node exec dev --preset npm=NODE_AUTH_TOKEN -- npm ci
Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
  npm  NODE_AUTH_TOKEN  8c11d0e2a97b3f46
Send them to node 'dev' (i-0123456789abcdef0) for one program? [y/N]
```

| Command | Who gets the secret |
|---|---|
| `kleya node exec`, `kleya node harness` | The program |
| `kleya connect` | The shell, and so everything that you start in it |
| `kleya node apply` | The script and every command of the job |
| `kleya node terminal` | The [terminal adapter](nodes.md#external-terminals-terminaladapter) on the Node. If it starts a terminal server such as `tmux`, that keeps the secret for all its later sessions. If the server runs already, the program may not get it at all. With `--local-adapter`, the command in the new terminal asks and sends |
| `kleya launch` | The job of `--remote-job` and the shell of `--connect` |

- **You have to agree at a terminal**, once for each command, whatever the number of stored secrets, or [in advance](#approving-secrets-in-advance). Otherwise nothing is sent, and the exit code is `10`. A session preset such as `github` has a question of its own.
- **`kleya launch` asks first.** If you decline or a secret is missing, nothing is launched. If a session or an approval ends before the Node is ready, the job and the shell are left out, the Node keeps running, and stderr has the commands to go on.
- **Your secret wins** over a variable of the same name in the machine settings, the job or the credentials of a Space. If it is a login of an agent, the other logins are removed. Start files of a shell on the Node, such as `~/.zshrc`, can still replace it.
- **A Node with another version of Kleya gets nothing** (exit `74`). Run `kleya node update dev`. With `--space`, the Node also needs a `kleya` of this version, which it [fetches itself](getting-started.md#6-update-kleya).

### What a Node can do with a secret

The program inherits the variable, with everything that it starts, and every other program of the same user on the Node can read it from the running process. That holds for one program as for all programs in a Space, and also for what goes on running after your session has ended. They can store it or send it on. Files in the directory where the program runs count too: an `.npmrc` in a repository decides which registry gets your token. Kleya cannot take a secret back. If you do not trust a Node any more, **end the secret at its issuer** and store a new one. `kleya node revoke`, `kleya space revoke` and `kleya terminate` name the secrets that the Node got.

Kleya puts a value into no command line, log, error message or file on a Node. `kleya-noded` holds it in memory until the program starts, or the last step of a job, and wipes it after a minute if no program asks for it. On Linux no program of the same user can read the memory of `kleyad` and `kleya-noded`, and they write no core dump. macOS has no such protection.

If the program itself runs `kleya`, for example `kleya space mount`, the daemon that this starts does not get your secrets, because it would keep them after their end. The login of `--preset aws` is the exception: the daemon needs it to reach the bucket of the Space, and it ends by itself. See [What the daemons get](configuration.md#what-the-daemons-get).

### Which Nodes got a secret

`kleya creds status` prints each stored secret, and then each Node that got one, the newest delivery first:

```text
secret  npm   NPM_TOKEN            8c11d0e2a97b3f46  not approved
sent    2026-12-26 18:31 UTC  dev  i-0123456789abcdef0  npm  NODE_AUTH_TOKEN  8c11d0e2a97b3f46  asked  copy until 2026-12-27 18:31 UTC
```

`one program` in place of `copy until ...` means that a command with `--preset` sent it. A variable that begins with `KLEYA_MCP_` belongs to an MCP server of a [Library](library.md#send-credentials-to-a-node). The 16 digits are a fingerprint. It says which value was sent, and changes each time you store the secret. `not approved` means that Kleya asks you before each delivery, and `approved until ...` that you have [allowed it in advance](#approving-secrets-in-advance). If the approval is for the MCP servers of a Library, their names follow. They do not say whether a server has changed since: `kleya library creds sync` checks that. In a line that begins with `sent`, `asked` and `approved` say which of the two it was. `kleya creds status npm` shows one secret, also after you have removed it. If a file cannot be used, the rest is printed, and the exit code is `2`.

The list is `~/.config/kleya/creds/deliveries.jsonl`. It contains no values, and Kleya never deletes it.

## Approving secrets in advance

So that a script or an agent on your machine can replace a Node while you are away, allow it for some hours:

```text
$ kleya creds approve agent npm --hours 12
Programs on these Nodes can read and keep these secrets, and each works until its issuer ends it, also after this approval has ended:
  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55
  npm    NPM_TOKEN                8c11d0e2a97b3f46
Send them without asking to every Node that this machine has launched or launches, for 12 hours, until 2026-12-27 06:30 UTC? [y/N] (60 s, then no) y
approved agent until 2026-12-27 06:30 UTC
approved npm until 2026-12-27 06:30 UTC
```

Until then, every command with `--preset`, and `kleya space creds sync --node`, sends these secrets without a question. Each time, stderr has a line, and the [list](#which-nodes-got-a-secret) an entry with `approved`:

```text
sending npm as NODE_AUTH_TOKEN (8c11d0e2a97b3f46) to node 'dev-2' (i-0123456789abcdef0) without asking: approved until 2026-12-27 06:30 UTC
```

- **Hours:** 12 without `--hours`, and 1 to 168. Approving again replaces the approval, also to make it shorter. The clock goes on while your machine sleeps.
- **Only at a terminal, and only by you.** No option answers the question. After 60 seconds without an answer nothing is approved.
- **For programs, or for the MCP servers of a Library.** Without `--library`, `kleya library creds sync` still asks. With `--library team`, the approval is only for the servers that this Library has now, and `--preset` still asks. A secret has one approval, and a new one replaces it. See [Approve servers in advance](library.md#approve-servers-in-advance).
- **Only this value.** If you store the secret again or remove it, its approval ends.
- **Only Nodes that this machine launched**, before or after the approval, and that enrolled by themselves. A Node that you enrolled with `kleya node enroll` or `--enrollment fingerprint` still asks. So does this machine, for its own Spaces.
- **Only secrets of `kleya creds store`.** `github`, `aws` and whatever a plugin or a binding supplies still ask, also in the same command. If a plugin or a binding has the name of your stored secret, it is used and the stored one is not. `approve` then exits `2`, names the program and where it lies, and says how to use the stored secret.
- **Only copies of up to 24 hours.** A longer `--ttl-hours` asks.

To end approvals early:

```bash
kleya creds approve --end npm    # one of them
kleya creds approve --end        # all of them
```

**Three things end at different times.** An approval that has ended only means that Kleya asks again. The copy that `kleya-spaced` on a Node holds goes after at most 24 hours, or with `kleya space creds revoke work --node dev-2`. For servers of a Library it is `kleya library creds revoke --node dev-2`. The secret itself works until its issuer ends it, and a program that had it can still use it.

**What an approval does not protect against.** It limits a program that makes mistakes: it cannot go on for days, or send a secret that you did not name. It does not limit the number of Nodes. And it is no protection from a program that runs as you on your own machine, which includes a coding agent there. Such a program can use the approval, launch a Node and send the secret to it. If it means harm, it can also write an approval itself, and on Linux read the secret from its file. If you do not trust what runs on your machine, do not store the secret there. If somebody sets the clock of your machine back, an approval can last longer.

### Replacing a lost Node

With an approval for `agent` and `npm`, these commands need nobody at the terminal. The Space has to be mounted on your machine, because the lost Node still holds the workspace:

```bash
kleya creds status --json                         # do the approvals last long enough?
kleya space ws attach work agent-1 --takeover
kleya space ws release work agent-1
kleya launch --name dev-2 --space work --ws agent-1
kleya node harness dev-2 --preset agent --preset npm --space work --ws agent-1 -- claude -p "…"
```

If the old Node still runs after all, it loses the workspace, and edits that it has not stored go to a [quarantine](spaces.md#getting-edits-back-from-a-quarantine).

You are still needed if the sign-in for AWS has ended, if the Keychain or the key store of the Space asks at the screen, or for a credential that expires, such as `github`. If the approval has ended, `kleya node harness` exits `10`, and the new Node keeps running without the agent.

## Interactive consent and syncing into Spaces

`kleya space creds sync` gives credentials to all programs that run in a Space on one machine, and not only to one program. `kleya-spaced` keeps them in memory, and never in a file.

```bash
# For this machine. It asks for each preset, and needs a terminal
kleya space creds sync work --preset github --preset aws

# For a Node
kleya space creds sync work --preset github --node dev

# Also store them encrypted in the bucket, where every member of the Space can read them
kleya space creds sync work --preset github --persist-s3

# Wipe the copy after 2 hours, also if the credential itself lives longer
kleya space creds sync work --preset github --ttl-hours 2

# Run a command with them
kleya space exec work --ws main -- gh auth status

# Remove them from memory
kleya space creds revoke work
kleya space creds revoke work --node dev
```

This removes the credentials from memory. The host stays a member of the Space, and credentials that it has already used or copied stay valid until they expire at their issuer. To end its membership, run [`kleya space revoke`](spaces.md#removing-a-member).

Declining any prompt exits with code `10` (`UserAborted`). So does running without a TTY, unless every secret is a stored one that goes to a Node and that you have [approved in advance](#approving-secrets-in-advance).

## Credential presets and allowed environment variables

A **preset** is a name for one kind of login. It decides which environment variables a program gets, and nothing else can be sent under this name:

| Preset | Allowed environment variables | Notes |
|---|---|---|
| `aws` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | All 3, and only temporary ones (`ASIA…`). Kleya asks AWS whether they belong to the account and role that you named |
| `github` | `GH_TOKEN` | Kleya asks GitHub whose token it is and when it ends. A token without an end is refused: store it as a [secret](#stored-secrets) of another name |
| `agent` | Exactly **one** of `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY`, `OPENAI_API_KEY` | A [stored secret](#stored-secrets), a dedicated signed grant or a `kleya-auth-agent` plugin |
| `gcp` | `CLOUDSDK_AUTH_ACCESS_TOKEN` | Kleya asks Google whose token it is and when it ends |
| `azure` | `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_CLIENT_SECRET` | All 3. The identity is `<tenant-id>/<client-id>` |
| `cloudflare` | `CLOUDFLARE_API_TOKEN` | The identity is the ID of the token, 32 hex digits |
| `git` | One or more of `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL` | The identity is the `SHA256:...` fingerprint of the one key in your `ssh-agent`. They end after 15 minutes. These fields replace the [author of the Space](spaces.md#author-of-commits) |
| Any other name, such as `npm` | One variable whose name ends with `TOKEN`, `KEY`, `SECRET` or `PASSWORD`, or `DATABASE_URL`, `MONGODB_URI`, `MYSQL_PWD`, `POSTGRES_URL` or `REDIS_URL` | A [stored secret](#stored-secrets), or a binding or plugin of that name |

All credentials of one command together may have up to **48 KiB**.

## Provider resolution order

For each `--preset`, Kleya uses the first of these sources that you have. If that one fails, it does not try the next:

1. **`KLEYA_SESSION_PROVIDER`** environment variable, the absolute path of a program. It counts for all presets.
2. **A [plugin](#building-custom-kleya-auth-name-plugins)** `kleya-auth-<preset>` in `capabilities.bin_dir` (e.g. `kleya-auth-github`, `kleya-auth-agent`).
3. **A [binding](#configuring-credentials-bindings)**: an entry in `credential_sources` of the Space, or else in `[credentials]` of the configuration.
4. **What you are signed in with**, for two presets: `github` uses `gh` for `github.com`, if it has exactly one account and keeps its token in the keyring of the system. `git` uses the key in your `ssh-agent`.
5. **The [stored secret](#stored-secrets)** of that name, for `agent` and every name that is no preset.

## Configuring `[credentials]` bindings

A binding says from which tool a preset comes, and whose login it must be. Write it in `~/.config/kleya/config.toml`. **Never put a token here:** `kleya config show` prints these lines.

```toml
[credentials]
aws = { provider = "aws-sso", selector = "dev-readonly", identity = "111122223333/Developer" }
github = { provider = "gh", selector = "github.com", identity = "alice" }
gcp = { provider = "gcloud", selector = "alice@example.com", identity = "alice@example.com" }
azure = { provider = "az", selector = "https://dev.vault.azure.net/secrets/sp-grant/0123456789abcdef0123456789abcdef", identity = "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222" }
agent = { provider = "macos-keychain", selector = "dev-assistant", identity = "alice" }
cloudflare = { provider = "op", selector = "aaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccc", identity = "0123456789abcdef0123456789abcdef" }
```

### Built-in providers

| Provider | Eligible presets | Selector format | Requirements & verification |
|---|---|---|---|
| `aws-sso` | `aws` | Named AWS SSO profile (`1..=128` label) | Uses `kleya-auth-aws` to read cached IAM Identity Center credentials exclusively from that named profile (ignores `source_profile`, `credential_process`, static keys, env vars) and verifies the assumed role via STS `GetCallerIdentity`. |
| `credsd` | `aws` | Named `creds` entry (`1..=128` label) | Runs `creds get --credential <selector> --format credential-process` (version 1) and verifies the resulting STS session against `<account>/<role>`. |
| `gh` | `github` | GitHub hostname (e.g. `github.com`) | Runs `gh auth token --no-refresh --hostname <host> --user <login>` and verifies login + `GitHub-Authentication-Token-Expiration` via `curl` over HTTPS. |
| `gcloud` | `gcp` | Google account email (must equal `identity`) | Runs `gcloud auth print-access-token <email> --quiet` and introspects via Google `tokeninfo`. |
| `ssh-agent` | `git` | `"current"` | Requires exactly one key in `ssh-add -l -E sha256`, confirms its `SHA256:` fingerprint, reads global `git config user.name` / `user.email`, and asks interactive approval per field. |
| `az` | `azure` | Versioned Azure Key Vault secret URI (`https://<vault>.<cloud-suffix>/secrets/<name>/<32-hex-ver>`) | Verifies the vault suffix matches `az cloud show`, fetches the secret value via `az keyvault secret show`, and verifies the detached `kleya-session-v2` issuer signature. |
| `op` | All except `git`, and names that are no preset | `<account-id>/<vault-id>/<item-id>` (three 26-char alphanumeric IDs) | Reads field labelled `kleya-<preset>` with biometric unlock disabled; requires an active manual `OP_SESSION` or `OP_SESSION_<account-id>`. Verifies detached `kleya-session-v2` signature. |
| `macos-keychain` | All except `git`, and names that are no preset | Label (`1..=128` ASCII alnum/`.`/`_`/`-`, starting with alnum) | Reads exact generic password under service `dev.kleya.session.<preset>` and account `<selector>`. Verifies detached `kleya-session-v2` signature. |
| `windows-credential-manager` | All except `git` | Label (`1..=128`, same rule) | Reads generic credential `Kleya/session/<preset>/<selector>` via the signed WSL PowerShell bridge ([WSL setup](../tools/windows-session/README.md)). Verifies detached `kleya-session-v2` signature. |

Kleya starts these tools with few environment variables: `HOME`, `PATH` and those that name their own files, such as `SSH_AUTH_SOCK`, `GH_CONFIG_DIR`, `CLOUDSDK_CONFIG`, `AZURE_CONFIG_DIR` and `WSL_INTEROP`. Only `op` gets `OP_SESSION*`. A tool may print up to **128 KiB** and has **30 seconds**.

## Dedicated session items

This part is for administrators who hand out logins that expire. For a token of your own, use a [stored secret](#stored-secrets).

The four providers that read a secret store (`macos-keychain`, `windows-credential-manager`, `op`, and `az`) expect a UTF-8 JSON `SessionGrant` object (for Windows Credential Manager, UTF-8 or UTF-16LE up to 2,560 bytes):

```json
{
  "identity": "alice",
  "verified": true,
  "expires": 1893456000,
  "values": {
    "OPENAI_API_KEY": "synthetic-example"
  }
}
```

Kleya does not trust the store alone. Whoever issues the item must sign it, with a signature in a file of its own (`mldsa65-ed25519`):

1. **Pin the issuer's public key** in `~/.config/kleya/session/<preset>.pub` as standard base64 of the **1,984-byte** raw composite public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key).
2. **Install the detached signature** in `~/.config/kleya/session/<preset>.sig` on each rotation as standard base64 of the **3,373-byte** raw composite signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature).
3. **Exact signed message:** Compact UTF-8 JSON with no trailing newline, `values` keys sorted lexicographically, and no ASCII escaping of Unicode:

```json
["kleya-session-v2","agent","macos-keychain","dev-assistant",{"identity":"alice","verified":true,"expires":1893456000,"values":{"OPENAI_API_KEY":"synthetic-example"}}]
```

Both signature halves must verify. Any `kleya-session-v1` signature, bare Ed25519 key/signature, missing file, mismatched binding tuple, or expired timestamp is rejected with exit code `2` (`ConfigInvalid`). Never sign a fabricated expiry for a permanent token.

> **Namespace separation:** Space root key envelopes (`KeyEnvelope`) use a completely separate namespace (`dev.kleya.space.<space>` on macOS Keychain, `~/.config/kleya/spaces/<space>.key` for `file`) and are never enumerated or read by session providers.

## Building custom `kleya-auth-<name>` plugins

If your logins come from a system that Kleya does not know, write a small program that gets them. Install an executable named `kleya-auth-<preset>` (for example `kleya-auth-agent` or `kleya-auth-aws`) in `capabilities.bin_dir`. It must belong to you or `root`, must not be a symlink, and nobody else may have the right to change it. Or point `KLEYA_SESSION_PROVIDER` to an absolute executable path to override all presets.

### Two-phase stdio protocol

`kleya` invokes your executable twice with two positional arguments, closed stdin, and expects one JSON object on stdout (<= 128 KiB, 30s timeout, exit `0` on success; nonzero exit denies access):

1. **Phase 1 — `kleya-auth-<preset> describe <preset>`** (runs before prompting the user; must not obtain or emit secrets):
   ```json
   {"identity":"alice","verified":true}
   ```
2. **Phase 2 — `kleya-auth-<preset> issue <preset>`** (runs only after interactive user approval on stderr):
   ```json
   {
     "identity": "alice",
     "verified": true,
     "expires": 1893456000,
     "values": {
       "GH_TOKEN": "ghs_..."
     }
   }
   ```

`kleya` rejects unknown JSON fields, duplicate keys in `values`, unverified grants, identity mismatches between `describe` and `issue`, expired timestamps (`expires <= now`), or variables outside the preset's allowlist — and never echoes raw plugin stdout or error text into diagnostics.

The exit code tells a broken plugin from a refused grant. A reply that is too long or is not the documented JSON record exits `74`. A well-formed reply that is not accepted, for example because the identity changed or the grant has expired, exits `2`.
