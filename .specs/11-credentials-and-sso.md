# 11 — Credentials and SSO

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** Repo-wide

Kleya separates interactive operator session grants from cloud compute provisioning credentials. Authentication, browser login, and account selection remain outside Kleya in the operator's external tooling.

## Responsibilities

`kleya` CLI is the sole process permitted to unlock operator native keyrings (`KeyEnvelope` in macOS Keychain, Windows Credential Manager, or 1Password) and prompt for interactive `stderr` consent during session credential issuance. Headless daemons (`kleyad`, `kleya-noded`, `kleya-spaced`) never read operator keychains or ambient cloud provisioning credentials directly; they receive only scoped, expiring, memory-only grants minted by `kleya` over owner-only `0600` Unix sockets or authenticated `kleya/core/1` sessions. Provisioning credentials stay isolated inside the invoked `kleya-node-<provider>` plugin; `kleya` links only the lightweight `kleya-auth-aws` crate (`aws-sso` + STS `GetCallerIdentity`, zero EC2/SSM/IAM/KMS) for operator session grants.

- [Clap](../crates/kleya-cli/src/clap_args.rs) parses `--provider`, `--region`, and `--profile` pass-through inputs.
- [Dispatch](../crates/kleya-cli/src/dispatch.rs) routes session auth through `kleya-cli/src/session/` (`kleya-auth-aws` + built-in adapters + `kleya-auth-<name>` plugins) and forwards cloud provisioning context to `kleya-node-<provider>`.
- Core crates (`kleya-core`, `kleya-net`, `kleya-daemon`, `node-core`, `library-store`, `node-daemon`) link zero cloud SDKs and never receive operator credentials.

## Session provider contract

Built-in adapters share the external provider's two phases, public identity description and authorized issuance. Only external providers use the executable protocol below. Calls receive two arguments, no stdin and one JSON result on stdout. A nonzero status denies access. All providers reject ambiguous sources and keep private diagnostics and values out of public identity fields.

1. `describe PRESET` returns public metadata such as `{"identity":"alice","verified":true}` without obtaining a grant. Use one identifier of 1–256 bytes with ASCII letters, digits or `-_.@:/+=`. AWS uses a 12-digit account number followed by a slash and role. Git uses the single agent key's SHA256 fingerprint.
2. After all confirmations, `issue PRESET` returns the same fields plus `expires` (Unix seconds) and `values` (an object of nonblank strings without NUL). The provider verifies the issued grant belongs to that identity. Kleya rejects a changed identity, unverified or expired grant, unexpected field or unsupported variable. The 48 KiB limit applies to the serialized combined packet before base64 encoding. Provider subprocesses have a separate 128 KiB output limit and a 30-second timeout.

| Preset | Allowed environment |
|---|---|
| git | One or more explicitly selected public fields from `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`. |
| github | `GH_TOKEN` |
| agent | One explicitly authorized `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY` or `OPENAI_API_KEY` |
| aws | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` |
| gcp | `CLOUDSDK_AUTH_ACCESS_TOKEN` |
| azure | `AZURE_CLIENT_ID`, `AZURE_TENANT_ID` and `AZURE_CLIENT_SECRET` |
| cloudflare | `CLOUDFLARE_API_TOKEN` |
| Any other name | One value, in one variable that passes the rule under [Stored secrets](#stored-secrets) |

**Built-in sources**

| Provider | Eligible preset | Selector and checks |
|---|---|---|
| `ssh-agent` | git | Selector `current` uses the local agent. Require exactly one key and confirm its SHA256 fingerprint. Offer the global Git user name and email as public metadata and require approval for the exact fields mapped to the author and committer variables. Require at least one approved field. No private key or Git config transfer. |
| `gh` | github | The selector is the GitHub hostname and the identity is the expected login. Confirm the authenticated user for the exact grant. Ignore ambient token overrides. Require an explicit binding when the GitHub account index contains inline credentials for the selected host. |
| `aws-sso` | aws | Select one named IAM Identity Center profile and its existing login via `kleya-auth-aws`. Verify the resulting temporary role session against the confirmed account and role via STS `GetCallerIdentity`. |
| `credsd` | aws | Select one named AWS Credential Daemon entry. Use the documented credential-process JSON interface of the local `creds` client. Require version 1, a complete session triple and a future expiration. |
| `gcloud` | gcp | Select the exact Google account. Verify the issued access token belongs to that principal and has a known expiry. |
| `az` | azure | The selector is a versioned Azure Key Vault secret URI and the identity is the tenant ID and client ID joined by a slash. Use two hyphenated GUIDs and a 32-hex-digit vault secret version. Use the signed-in Azure CLI to access only that dedicated expiring service-principal grant. Validate the vault endpoint against the active Azure cloud and verify both IDs. |
| `op` | agent, github, aws, gcp, azure, cloudflare | Select a dedicated 1Password item by the stable IDs of its account, vault and item joined by slashes. Require an existing authorized CLI session. |
| `macos-keychain` | agent, github, aws, gcp, azure, cloudflare | Select one generic password item under the Kleya session service for the current user. |
| `windows-credential-manager` | agent, github, aws, gcp, azure, cloudflare | Select one generic credential under the Kleya session namespace for the interactive Windows user. |
| `stored` | agent, and every name that is not a preset | A secret that the operator has [stored](#stored-secrets) with `kleya creds store NAME`. It needs no binding and is used if neither a plugin nor a binding for the name exists |

`op` and `macos-keychain` also serve every name that is not a preset, with the identity rules of `agent`. `windows-credential-manager` does not, because its signed helper knows only the presets. The plugin of such a name is `kleya-auth-<name>`. Their grants need an expiry, as for a preset.

For either native store, the selector is a single ASCII label of 1–128 letters, digits, dots, underscores or hyphens, starting with a letter or digit.

Only `aws-sso` and `credsd` use a profile or daemon entry name as the selector. Store-backed AWS bindings retain their store selectors. All built-in AWS sources require the exact confirmed `account/role`. Verify the returned session with STS `GetCallerIdentity` using only that grant. Reject a different account, role or principal type. Kleya never falls back to provisioning credentials.

Native stores and 1Password accept only dedicated, operator-provisioned session items. The lookup key is scoped by preset and selector. macOS uses service `dev.kleya.session.<preset>` and account equal to the selector. Windows uses target `Kleya/session/<preset>/<selector>` and accepts UTF-8 or UTF-16LE JSON within the 2560-byte blob limit. The signed Windows helper runs locally under the current user's Windows session via WSL. Use a trusted installation path, a private request/response pipe and the same validation as on macOS. Reject unavailable interop, untrusted helpers and mismatched users. Do not enumerate stores, read unrelated application entries, sync caches or change access controls.

Companion Spaces credential attachments managed through `kleya space creds` reuse the same two-phase `describe` and `issue` contract, preset variable allowlists, identity checks, and non-manufactured expiry rules. Space root key envelopes (`KeyEnvelope`) use a separate store namespace from session items: `~/.config/kleya/spaces/<space>.key` (`0600` in a `0700` directory) for `--key-store file` (default), service `dev.kleya.space.<space>` with account `<space_id>` on `macos-keychain` (storing `ML-DSA-65` as its 32-byte FIPS 204 seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)` so the serialized `KeyEnvelope` stays under 400 bytes, well below Windows Credential Manager's 2560-byte blob limit), `op read <key_selector>` for `op`, or `windows-credential-manager` under WSL/Windows. Neither capability enumerates or reads the other's store namespace.

Each dedicated item, including the Azure vault secret, contains the existing `SessionGrant` issue payload for one preset. Match the expected identity and verify its binding to the returned authority independently of the item's `verified` flag. Use authoritative service identity and expiry checks or an issuer-signed attestation bound to the exact grant. Reject unknown expiry, permanent tokens, refresh material, ambiguous identities and extra variables. Never manufacture an expiry for a long-lived secret. The source `stored` has rules of its own, described in [Stored secrets](#stored-secrets). It needs no attestation, and its values never go to a bucket.

Dedicated store items in `macos-keychain`, `windows-credential-manager`, `op` and `az` use the detached issuer signature format and verify a composite `mldsa65-ed25519` attestation before issuing a `SessionGrant`. `~/.config/kleya/session/<preset>.pub` holds the base64-encoded 1,984-byte raw public key (`1,952`-byte FIPS 204 `ML-DSA-65` public key concatenated with `32`-byte `Ed25519` public key), and `<preset>.sig` holds the base64-encoded 3,373-byte raw signature (`3,309`-byte `ML-DSA-65` signature concatenated with `64`-byte `Ed25519` signature) over the compact UTF-8 JSON tuple `["kleya-session-v2", preset, provider, selector, grant]`. Both signature halves must verify; any other key or signature length, or a `kleya-session-v1` attestation, fails with `ConfigInvalid`.

The [Windows bridge](../tools/windows-session/README.md) verifies the intended SID, and the CLI verifies the pre-signed helper script (`kleya-session.ps1` and `kleya-session.sig`) as a 64-byte `Ed25519` signature against the embedded 32-byte `bridge.pub` key through `aws-lc-rs`.

The [schema](canonical-types.schema.json) names the two successful provider records `SessionIdentity` and `SessionGrant`. `SessionPacket` contains an integer `generation` timestamp, earliest `expires` timestamp, and combined `values` map. Preset-specific keys, identity checks and expiry are enforced in [session.rs](../crates/kleya-cli/src/session.rs). Consent requires terminal input and stderr.

In addition to the built-in session providers (`ssh-agent`, `gh`, `aws-sso` via `kleya-auth-aws`, `credsd`, `gcloud`, `az`, `op`, `macos-keychain`, `windows-credential-manager`), operators may install custom per-provider auth plugins named `kleya-auth-<name>` inside `capabilities.bin_dir` (verified for owner UID, non-group/world-writable mode, and non-symlink path) implementing the identical two-phase `describe PRESET` and `issue PRESET` stdio JSON protocol (`128 KiB` output cap, 30-second timeout). `KLEYA_SESSION_PROVIDER` remains supported as an explicit absolute-path override across all presets. Issued `SessionPacket` payloads are delivered exclusively in memory to `kleya-spaced`, to `kleya-noded` for the programs of one command, or to `kleya-noded` for the [MCP servers of a Library](#credentials-for-the-servers-of-a-library), rather than through legacy SSH `SendEnv` helpers.

## Stored secrets

`kleya creds store NAME [--variable VARIABLE]` keeps a secret on the operator's machine, so that programs on Nodes can get it as an environment variable. It is meant for what works until its issuer ends it, such as the login of a coding agent, a registry token or the key of an MCP server. The command asks for the value on the terminal without showing it, or reads one line from stdin if that is not a terminal. A value is 1 to `SECRET_BYTES_MAX` printable ASCII characters without spaces. Storing a name again replaces its value and variable. `kleya creds remove NAME` deletes both, and succeeds if there is nothing. Neither command prints the value. On a Node, `store` is refused (`2`), because the secret would stay on the disk there. A Node is a machine whose runtime directory is `/run/kleya`, or on which `/run/kleya/kleyad.sock` exists, or is hidden from this user, while `KLEYA_RUNTIME_DIR` is not set.

**Names.** A [`SecretName`](01-domain-model.md#identifiers-and-names) begins with a letter. The presets `aws`, `azure`, `cloudflare`, `gcp`, `git` and `github` have sources of their own and cannot be stored (`2`). A permanent token for such a service gets another name, for example `kleya creds store gh-bot --variable GH_TOKEN`. `agent` takes only a variable of its preset, and `CLAUDE_CODE_OAUTH_TOKEN` without `--variable`, the token that `claude setup-token` prints. Every other name needs `--variable`, and the error has a complete command as an example, with the name in upper case and `_TOKEN`: `kleya creds store npm --variable NPM_TOKEN`. No other name or prefix has a meaning.

A name stands for one value in one variable, from whichever source. A service that needs two secrets gets two names, and so do two logins: `kleya creds store codex --variable CODEX_API_KEY` stands beside `agent`. There are at most `SECRETS_MAX` stored secrets.

**Variables.** A variable of a secret begins with a letter and consists of at most 128 characters of `A-Z`, `0-9` and `_`. It ends with `TOKEN`, `KEY`, `SECRET` or `PASSWORD`, with at least one character before that, or is one of these full names: `DATABASE_URL`, `MONGODB_URI`, `MYSQL_PWD`, `POSTGRES_URL` and `REDIS_URL`. It does not begin with `DYLD_`, `GIT_`, `JJ_`, `KLEYA_`, `LD_` or `SSH_`.

Seven variables of presets are also valid, but only in a grant of their preset: the four of `git`, `AWS_ACCESS_KEY_ID`, `AZURE_CLIENT_ID` and `AZURE_TENANT_ID`. `kleya` checks each variable when it is stored or given in an option (`2`). `kleya-spaced` checks it again, does not know the preset and so accepts these seven in every packet, and refuses the whole packet if one variable is not valid. The rule is one function in [secrets.rs](../crates/kleya-core/src/secrets.rs).

An error about a name or variable that is not allowed does not repeat what was typed. It can be the secret itself, as in `--preset npm=VALUE`. The error says that the name of a variable belongs there, and that a secret which was typed there is now in the history of the shell. For the same reason a usage error of `kleya creds`, or of a command with `--preset` or `--variable`, leaves out what was typed.

**Which source counts.** For every name the order is `KLEYA_SESSION_PROVIDER`, the plugin `kleya-auth-<name>`, the binding in `[credentials]` or of the Space, the stored secret. Only the first one that exists is used. If that is not the stored secret, `store` and `status` say so on stderr, and `approve` refuses the name (`2`). Each names the program and where it lies, or the setting, and what the operator does to have the stored secret used: move the plugin out of `capabilities.bin_dir`, remove the binding, or unset the variable. Kleya does none of it itself.

**Storage.** `~/.config/kleya/creds/secrets/<name>.json` holds the variable, the fingerprint and the time. On Linux it also holds the value, not encrypted, like the key file of a Space, so every program of the user can read it. On macOS the value is in the Keychain, service `dev.kleya.creds`, account `<name>`. The Keychain is reached through its API and never with the value as an argument of a program. macOS can ask at the screen before it gives the value to a `kleya` that did not store it, for example after an update. If stdin or stderr is not a terminal, `kleya` does not let macOS ask, sends nothing and exits `10`. `store` and `remove` also delete an item that another version of `kleya` has stored, and every item of this service and account if several keychains of the user have one. macOS does not say why it keeps an item, and the command then exits `74` and says what helps. If `store` is stopped after it has deleted the old value, the file has no value that matches it, so nothing is sent until the secret is stored again.

Files below `creds/` have mode `0600` in directories with `0700`. Those of secrets and approvals are replaced atomically. One that is a symbolic link, belongs to somebody else, can be read by others or is not valid is not used, and neither is a directory of that kind: the command exits `2` and names the path. `store` replaces and `remove` deletes such a file of a secret without reading it. An [approval](#approval-in-advance) that is not used counts as none, and the reason that is given names its path.

**Fingerprint.** `store` makes a random salt of 32 bytes and keeps it in the file. The fingerprint is the first 16 hexadecimal digits of the BLAKE3 digest of the value, keyed with the salt. It says which stored value is meant and does not help somebody without the file to guess a short password. Each `store` gives a new one, also for the same value. If a value does not match the fingerprint in its file, it is not used (`2`). The operator is shown the name, the variable and the fingerprint as the identity. It means only that the operator stored the secret on this machine.

**Expiry.** Kleya does not know when a stored secret ends and does not claim to. `expires` of its packet is the time at which Kleya wipes its copy in a daemon: `SECRET_COPY_HOURS` after the question, or what `--ttl-hours` says, from 1 to `SECRET_COPY_HOURS_MAX`. No daemon keeps the copy for a single program that long: `kleya-noded` gives it to the program within `RUN_CREDENTIALS_SECONDS` or wipes it. For a source with an expiry, `--ttl-hours` can only shorten it. A value outside the range is a usage error (`2`). A packet from several sources ends as a whole with the first of them. This source is the one exception from the rule that an expiry must come from the issuer.

**Where it may go.** Only into the memory of one host for each consent: to the programs of one command, to the `kleya-spaced` of the host that `kleya space creds sync` names, to the `kleya-noded` that `kleya library creds sync` names, for MCP servers, or to [MCP servers on this machine](#secrets-for-mcp-servers-on-this-machine). The operator consents at the terminal, or with an [approval in advance](#approval-in-advance). `--persist-s3` together with a stored secret is refused (`2`) before anything is asked or sent. Every member of a Space can read `grants/current.sealed`, also a Node with access to a single workspace, and whoever has read a stored secret can use it until its issuer ends it.

**Core dumps.** `kleya creds store`, `kleya space creds sync`, `kleya library creds sync`, `use`, `run` and `start-server`, every command with `--preset` and `kleya-spaced` forbid their core dumps before they hold a value. On macOS the limit is 0. On Linux it is 1 byte: with 0, the kernel still gives the memory to the program that `core_pattern` names, such as `systemd-coredump`, and with 1 it gives it to nobody. On Linux, `kleya space exec` makes itself undumpable until its program starts, and `kleyad serve` and `kleya-noded serve` for as long as they run, because a packet passes through both. Then they leave no core dump, and other programs of the same user cannot read their memory. The programs that `kleya-noded` starts are ordinary ones. macOS has nothing like it.

**If a Node is not trusted any more**, `kleya node revoke` and `kleya space revoke` are not enough: the operator ends the secret at its issuer. Both commands say so and name the secrets that this Node got according to the list of deliveries. `kleya terminate` names them too, after the Node is gone, because a program there can have passed them on. If the list is not complete, all three say that.

## Secrets for programs

Every command that starts a program on a Node takes `--preset NAME[=VARIABLE]`, once for each secret, which is a preset or a stored secret. Only the programs that this command starts get them. `VARIABLE` gives the value another variable for this one use, such as `--preset npm=NODE_AUTH_TOKEN`, under the same rule. It is refused for `git`, `aws` and `azure`, which have several values. A name can be given twice with two variables.

| Command | Which programs get the values |
|---|---|
| `kleya node exec`, `kleya node harness` | The program |
| `kleya connect` | The login shell, and so everything that is started in it |
| `kleya node apply` | The script and every command of the `RemoteJob` |
| `kleya node terminal` | The terminal adapter on the Node. Whether it passes them to the program is up to it: a terminal server that runs already keeps its own environment, and one that the adapter starts keeps the values for all its later sessions. With `--local-adapter`, the options go to the `kleya node harness` in the new terminal, which asks there |
| `kleya launch` | The job and the shell of `--connect`. Without either, and with `--enrollment fingerprint`, `--preset` is refused (`2`) |

`kleya space exec` has no `--preset`, because it runs on the host where its program runs. It gets what `kleya space creds sync SPACE --preset NAME[=VARIABLE]... [--node HANDLE]` has brought to that host, for every program that is started in the Space there.

**Which value wins.** The secret of the command replaces a variable of the same name from the machine settings, a job and a [synced packet of the Space](spaces/specs/06-ipc-and-daemon.md#kleya-space-command-mapping). If it is a variable of the `agent` preset, the others of that preset are removed, wherever they come from. Settings that the program reads by itself, such as the start files of a shell, come later and can replace anything.

**All or nothing.** If one secret is missing, has ended, is refused or cannot be delivered, none is sent and no program starts. stderr names the secret and the command that helps. Two secrets for the same variable are refused (`2`), and so are two variables of the `agent` preset, whichever names they have. A program thus gets one login, which the operator chooses: `--preset agent -- claude` or `--preset codex -- codex exec`. A command names at most `PRESETS_MAX` secrets. All of this holds for `kleya space creds sync` too.

**The question.** Presets with an expiry ask one by one. All stored secrets that no [approval](#approval-in-advance) covers are in one question. An operator who wants only some of them declines and names fewer:

```text
Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55
  npm    NODE_AUTH_TOKEN          8c11d0e2a97b3f46
Send them to node 'dev' (i-0123456789abcdef0) for one program? [y/N]
```

The end of the last line says who gets them:

| Command | End of the question |
|---|---|
| `kleya node exec`, `harness`, `terminal` | `to node 'dev' (i-0123456789abcdef0) for one program?` |
| `kleya node apply` | `… for one job?` |
| `kleya connect` | `… for one shell?` |
| `kleya launch` | `to the new node 'dev' for its job?`, `for its shell?` or `for its job and its shell?` |
| `kleya space creds sync` | `… for programs in space 'work', until 2026-12-27 18:30 UTC?` |

If a secret has an approval that does not cover this delivery, a line before the question says why, such as `npm (8c11d0e2a97b3f46) needs an answer: its approval ended at 2026-12-27 06:30 UTC`. Without any approval, the question stands alone.

The question comes before the terminal becomes raw. A Node that waits for its first contact is paired before the question, so that it names a machine that is known.

If stdin or stderr is not a terminal and an approval does not cover every secret, no source is asked for a value, nothing is sent, stderr says why, and the exit code is `10`.

**Delivery.** The same steps serve every command. For `kleya space creds sync`, `kleya-spaced` keeps the copy, and steps 2 and 4 are left out:

1. `kleya` resolves the handle once, to a `HostBinding`, and keeps to it even if another Node gets the name later. It checks the sources, variables and approvals, asks what no approval covers, and gets the values. The question names the Node and its immutable host ID. A binding that is not `paired` is refused (`2`). `kleya launch` checks the sources before it contacts the provider, asks once the provider has settled the launch and before it starts anything, and gets the values once the Node is ready.
2. It opens the `kleya/node/1` session in which the program will start. A Node that is [not ready](06-launch-and-connect.md#commands-on-a-node-that-is-not-ready) (`8`), unless that is ignored, or that has [another revision](nodes/specs/01-protocol-and-readiness.md#stream-roles-and-control-framing-kleyanode1) (`74`) is refused there, before it has got anything. If `KLEYA_ALLOW_REVISION_MISMATCH=1` admits another revision, `kleya` first asks its [control socket](nodes/specs/01-protocol-and-readiness.md#control-socket) for `health`. An older `kleya-noded` says that all is well whatever it is sent, but not in the present form, and gets nothing (`74`). Only the kind of the answer counts here, because builds differ in what they say about the Node.
3. It reads the binding, the approvals and the clock again. If the binding is gone or not `paired` any more, or has another `nonce` or `node_endpoint`, or if a grant has ended, nothing is sent (`2`). The same holds if an approval that was needed does not cover the delivery any more (`10`). A secret about which a person has just answered needs none. Then it [records the delivery](#deliveries-of-stored-secrets) of each stored secret, and writes the line of each secret that goes without a question. Both can wait, for a disk or for a terminal that is paused, so it then looks at the binding, the approvals and the clock once more, and sends the packet. For a program that is `run-credentials`, with an identifier of 32 random bytes, in `CoreFrame::CapabilityControl` over `kleya/core/1`, after its post-quantum handshake. A packet that is too large is refused (`2`) before it is recorded.
4. The `Run`, `Shell`, `Terminal` or `Apply` request names the identifier. `kleya-noded` puts the values into the environment of the program and forgets them. For a job it keeps them until the last step has started. For an identifier that it does not hold it starts nothing, and gives the reason `credentials of this run are gone`; `kleya` exits `74`. An answer to `run-credentials` other than `ok` ends the command too (`74`).

`kleya launch` delivers to the job and to the shell separately, with steps 2 to 4 for each, and gets the values anew for each. If a session of another program or an approval has ended by then, the session with the Node cannot be opened, or a delivery fails, the job or shell and everything after it is left out. The Node keeps running, and stderr has the commands that do the rest. `kleya-noded` wipes a packet that no request has named within `RUN_CREDENTIALS_SECONDS`, and holds at most `RUN_CREDENTIALS_MAX`. A packet of a run is at most `RUN_CREDENTIALS_BYTES_MAX`, less than the 48 KiB of others, because it has to fit one IPC frame after base64. A packet that is too many, too large, expired or under an identifier in use is refused.

**What a variable does not protect.** The program and everything that it starts inherit the values. Every other program of the same user on the Node can read them from the running process. It lasts as long as the last of these processes, also after the session has ended. A program can print or store them, and files in the directory where it runs can make it send them elsewhere: an `.npmrc` in a repository decides which registry gets the token of `npm`. Kleya cannot take them back, also not with `kleya node revoke`. Kleya itself never puts a value into the arguments of a program, a log, an error message, the output of `status`, a shell profile or any file on a Node. `kleya` overwrites its packet when it is sent, and `kleya-noded` when the program, or the last step of a job, has the values. The heap of `kleya-noded` is wiped wherever it is freed, so this covers the copies that it makes to read a packet and to start a program too. Other copies are not overwritten: those in the frames that pass through `kleya` and `kleyad` on both machines, and in `kleya-noded` what is left on a stack, or for a moment in the new process before it becomes the program. They can stay in memory of these processes until it is used again. On Linux no other program of the user can read that of `kleyad` and `kleya-noded` (see **Core dumps** above). The kernel has the environment of the program for as long as this runs.

## Approval in advance

`kleya creds approve NAME...` allows Kleya to send these stored secrets without a question to the Nodes that this machine launches, for a limited time. An agent or script on the operator's machine can then replace a Node with nobody at the terminal.

```text
kleya creds approve NAME... [--library LIBRARY] [--hours HOURS]
kleya creds approve --end [NAME...]
```

**Giving it.** The operator names each secret, and nothing approves all of them. The command reads them, says what it allows and asks. The answer defaults to no and counts for all names:

```text
Programs on these Nodes can read and keep these secrets, and each works until its issuer ends it, also after this approval has ended:
  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55
  npm    NPM_TOKEN                8c11d0e2a97b3f46
Send them without asking to every Node that this machine has launched or launches, for 12 hours, until 2026-12-27 06:30 UTC? [y/N] (60 s, then no)
```

stdin and stderr must both be terminals, and what was typed before the question does not count. There is no `--yes`, no variable and no configuration key that gives an approval. Each secret has at most one approval, and a new one replaces it. If one is in force, a line before the question says until when and for what, so a no shows it and leaves it as it is. If a secret is stored again or removed while the question waits, or the clock is set back or passes the end, nothing is approved (`2`). stdout has a line for each approval, such as `approved npm until 2026-12-27 06:30 UTC`, and stderr says that every program of the user can use it. If a Space has a source of its own for a name, stderr says that the approval does not count there. `--end` ends the approvals of the names, or all without a name. It asks nothing, needs no terminal, and succeeds if there is none.

**What it covers.** A secret goes without a question if all of this is true:

- It comes from the source `stored`, and the fingerprint of the value that is about to be sent is that of its approval. The variable of a single use does not matter. What a plugin, a binding or a preset with an expiry supplies is not covered, so `github` still asks.
- It is for the programs of one command or, with `kleya space creds sync --node`, for the programs in a Space. With `--library`, it is for [MCP servers](#approval-for-mcp-servers) instead, and all of them are in the approval as they are now.
- The Node was launched by this machine and enrolled by itself: its `HostBinding` here is `paired` and has the enrollment `secret`. Only a machine that could open the secret of that launch gets such a binding. It does not matter whether the launch was before or after the approval. A name counts for nothing, so a Node that somebody else launched in the same account has no binding here and gets nothing. A machine that was enrolled with a fingerprint is not covered, also not one that took the place of a launch or of a binding that was removed. Neither is this machine itself.
- The copy on the Node ends after at most `SECRET_COPY_HOURS`. A longer `--ttl-hours` needs a person.
- The approval has not ended.

`kleya launch` checks this before it contacts the provider, when there is no binding yet, with the enrollment that the launch will have. The binding itself is checked before anything is sent.

Storing or removing a secret ends its approval, and `store` says so on stderr. Each `store` makes a new fingerprint, so the approval does not come back when the same value is stored again.

Nothing is sent unless a command names the secret. If a command names others too, those still ask. Each secret that goes without a question writes a line to stderr before anything is sent:

```text
sending npm as NODE_AUTH_TOKEN (8c11d0e2a97b3f46) to node 'dev-2' (i-0123456789abcdef0) without asking: approved until 2026-12-27 06:30 UTC
```

### Approval for MCP servers

`kleya creds approve NAME... --library LIBRARY [--hours HOURS]` approves stored secrets for the servers that a [Library](nodes/specs/06-library.md) now has for them, instead of for programs. [`kleya library creds sync`](#credentials-for-the-servers-of-a-library) then sends them without a question. Every rule above holds here too. The question names each server with its URL or command:

```text
Programs on these Nodes can read and keep these secrets, and each works until its issuer ends it, also after this approval has ended:
  docs  9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
Send them without asking to every Node that this machine has launched or launches, for these servers as they are now, for 12 hours, until 2026-12-27 06:30 UTC? [y/N] (60 s, then no)
```

- **What the question names.** If a server has more than its URL or command shows, further lines name it: each variable and header without a credential, the directory, the files of its plugin, and a program without an exact version. They have no values, and point to `kleya library check`.
- **What it keeps.** The name of each server and the digest of its whole definition: command, arguments, environment, directory, URL, headers, credentials and harnesses, and for a server of a plugin all files of the plugin. The Library is read once, so the approval is for what the question showed. A name that no server of the Library uses, and a Library that is not valid, are refused (`2`).
- **What it covers.** Every server that would get the secret has to be in the approval with the same digest. If one is new or has changed, the secret is not covered: on a terminal `creds sync` asks, and otherwise it sends nothing and exits `10` with the name of the server and the `approve` command. This is checked again right before the values are sent. Other changes of the Library and fewer servers do not matter, and neither does the name of the Library.
- **Changes on the Node.** If the Node reports that an item of its Library is modified or missing, no approval covers a server there, because the harness can start or call another one. On a terminal `creds sync` asks, and otherwise it exits `10`. This finds accidents and edits, and no Node that lies.
- **One approval for each name.** With `--library` it covers these servers and no program, and without it programs and no server. A new one replaces the earlier one. An operator who needs a value in both ways, or for two Libraries, stores it under two names.
- **What it does not notice.** A program that is on the Node already, one that a package registry delivers, and a file of a skill that an argument names. A skill or another server of the Library runs as the same user and can read the key of an approved server. The approval keeps a changed entry from redirecting a key. It is no protection from an author whose skills or servers the operator installs.

**Three different ends.** `kleya creds approve --end` says on stderr that Nodes which got a secret can still use it, that `kleya creds status` names them, and that only the issuer can end that:

| What ends | When | What it means |
|---|---|---|
| The approval | After its hours, with `--end`, or when the secret is stored again or removed | Kleya asks again before it sends the secret to any Node. Nodes that have it keep it |
| The copy that a daemon on a Node holds | At most 24 hours after a delivery under an approval, otherwise after `--ttl-hours`, or with `kleya space creds revoke SPACE --node HANDLE` or `kleya library creds revoke --node HANDLE` | New programs do not get the secret from Kleya. Programs that have it keep it for as long as they run, and can have stored it |
| The secret itself | When its issuer ends it, which the operator can ask for there | It works nowhere any more. Nothing else helps if a Node that had it is not trusted |

**Time.** The end is a time of day on the operator's machine, so an approval also ends while the machine sleeps. If the clock shows a time before the approval was given, the approval is not used. A clock that is set back to a later time than that is not noticed, and the approval lasts longer by as much. The copy on a Node does not: if the clock is set back while a command runs, so that the copy would last longer than `SECRET_COPY_HOURS`, nothing is sent (`10`). A delivery that has passed step 3 is completed. If the machine falls asleep in that moment, that can be after it wakes up.

**Storage.** `~/.config/kleya/creds/approvals/<name>.json` is a [`SecretApproval`](cli/specs/canonical-types.schema.json), on macOS too. It holds the fingerprint, two times and, with `--library`, the servers, and not the value. If `servers` is there but empty, `null` or not valid, the file is not valid: it never counts as an approval for programs. A file whose end is not 1 to `APPROVAL_HOURS_MAX` hours after its beginning is not valid. `--end` deletes and a new approval replaces a file without reading it further.

**What this protects against.** The approval sets bounds for a program that makes mistakes: one that goes on for days, or names a secret or a machine that the operator did not mean. It does not limit the number of Nodes. A Node cannot use, see or extend an approval, and neither can another user of the machine. It does not stop a program of the same user on the operator's machine that sets out to get a secret, and that includes an agent that runs there. Such a program can write the approval itself, answer the question through a terminal that it opens, or start `kleya` with another environment. On Linux it can read the secret directly. Kleya does not sign the file, because the same program could use the key. And whoever has the secret on a Node can pass it on.

## Deliveries of stored secrets

`~/.config/kleya/creds/deliveries.jsonl` has one line for each delivery of a stored secret to a Node: the time, the name of the Node that the command used and its immutable host ID, the name of the secret, the variable (for an MCP server its `KLEYA_MCP_` variable), the fingerprint, whether an approval covered it (`approved`, `false` after a question), and until when a daemon on the Node keeps a copy, which a delivery to one program does not have. The value is never in the list. What another source supplies ends by itself and is not listed, and neither is a delivery to this machine.

- Kleya only adds lines at the end. One write brings the entries of a command, with a line feed before and after them, and they are on the disk before anything is sent. Empty lines mean nothing. If that fails, nothing is sent (`74`). Two commands at once therefore need no lock.
- A delivery that fails after its entry stays in the list, because the Node may have got the secret.
- A line that cannot be read, for example after a power failure, stops no delivery and harms no other line. Every command that reads the list names the file and the line, and says that the list is not complete.
- If the file is of the kind that is not used (see **Storage** above) or has reached `DELIVERIES_BYTES_MAX`, no stored secret is sent (`2`). The message has the command that helps: `mv -n ~/.config/kleya/creds/deliveries.jsonl ~/.config/kleya/creds/deliveries-<time>.jsonl`, with the Unix time filled in. The next delivery begins a new file. Commands that read the list read every `deliveries*.jsonl`, so the old entries still count.
- Ending an approval, storing or removing a secret, and revoking or terminating a Node keep the list, because it says who may still have a secret.

`kleya creds status [NAME] [--json]` prints one line for each stored secret with its variable, its fingerprint and the end of its approval if one is in force, with the MCP servers if it is for some, and then the Nodes that got one, the newest delivery first. Repeated deliveries of the same value in the same variable to the same host ID are one line, with the last delivery and the latest end of a copy. With a name it prints only what concerns that secret, also if it is not stored any more. It reads no value from the Keychain and never asks:

```text
secret  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55  approved until 2026-12-27 06:30 UTC
secret  docs   DOCS_TOKEN               9c04e7a15d2b8f36  approved until 2026-12-27 06:30 UTC for the server docs
secret  npm    NPM_TOKEN                8c11d0e2a97b3f46  not approved
sent    2026-12-26 18:31 UTC  dev  i-0123456789abcdef0  npm  NODE_AUTH_TOKEN  8c11d0e2a97b3f46  asked  copy until 2026-12-27 18:31 UTC
sent    2026-12-26 18:20 UTC  dev  i-0123456789abcdef0  agent  CLAUDE_CODE_OAUTH_TOKEN  3f2a91c04b1d7e55  approved  one program
```

The last column of a delivery to one command is `one program`, also for a job or a shell. The columns are separated by single tabs. `not approved` means that Kleya asks before each delivery. Names of Nodes are [escaped](design-guidelines.md#text-from-other-hosts). `--json` prints a [`CredsStatus`](cli/specs/canonical-types.schema.json) in a `data` envelope. If a file or a line of the list cannot be used, the rest is printed, stderr names it and the exit code is `2`. In JSON, `complete` is `false` if that concerns the list. A secret whose approval cannot be used is `not approved`.

## Credentials for the servers of a Library

`kleya library creds sync LIBRARY --node HANDLE [--ttl-hours HOURS]` sends the credentials that the MCP servers of a [Library](nodes/specs/06-library.md) name. A name is a stored secret or a preset, with the sources and their order from above. `kleya` renames each value to the variable that the configuration of the server reads, `KLEYA_MCP_<SERVER>__<NAME>`, and leaves out every other value of a grant. The variable with which a secret was stored does not matter here.

- **What the operator sees.** Before the first question, stderr lists the Node and each server with its URL or command, the name of the credential, and the variable or header that gets it. Each question names the servers again:

  ```text
  Programs on the Node can read and keep these secrets, and each works until its issuer ends it:
    docs    9c04e7a15d2b8f36  for docs (https://mcp.example.com/docs)
    deploy  51be07d3c9a8f264  for deployment-api (./bin/deployment-api)
  Send them to node 'dev' (i-0123456789abcdef0) for these servers, until 2026-12-27 18:30 UTC? [y/N]
  ```

- **All or nothing.** If one credential has no source, is refused or has a value that cannot go where the Library puts it, none is sent.
- **One version of the Library.** The questions, the values and the digest in the packet come from one reading of the Library. The Node takes the packet only if it has the same digest, so a server that has changed does not get a secret that was meant for the earlier one.
- **A person at a terminal**, unless every credential is a stored secret with an [approval for these servers](#approval-for-mcp-servers). Then stderr has a line for each variable, such as `sending docs as KLEYA_MCP_DOCS__AUTHORIZATION (9c04e7a15d2b8f36) to node ...`.
- **The end.** `kleya-noded` wipes all values of a packet at the earliest of their ends, which is not the end of the secret itself. The exact rules are with the [control socket](nodes/specs/01-protocol-and-readiness.md#control-socket). From two hours before the end, `kleya status` names it as a [problem](cli/specs/01-command-tree.md#what-is-a-problem).

`kleya library creds revoke --node HANDLE` wipes them earlier. Programs that run keep what they got. `kleya node revoke` does not wipe them, and afterwards this host cannot do it either.

No daemon that `kleya` starts gets a `KLEYA_MCP_` variable (see [Environment of a daemon](#environment-of-a-daemon)).

## Environment of a daemon

A daemon outlives the shell, script or harness in which somebody runs `kleya`, and also the end of a secret that this program has from `--preset`. So `kleya` starts `kleyad` and `kleya-spaced serve` with an empty environment and only these of its own variables:

| Variables | What needs them |
|---|---|
| `HOME`, `USER`, `LOGNAME`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`, `XDG_STATE_HOME`, `TMPDIR` | State, sockets, caches, the settings of `jj`, the files of the AWS login, and the program of a `credential_process` |
| `PATH` | `git`, `jj`, `sudo` and `mount` on Linux, and a `credential_process`. The daemon [cleans it](core/specs/04-supervision-and-updates.md#programs-that-a-daemon-starts-by-name) |
| `DBUS_SESSION_BUS_ADDRESS` | `systemctl --user` of `kleyad`, and a `credential_process` that asks a key store |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, also in lower case, `SSL_CERT_FILE`, `SSL_CERT_DIR` | Relays, the bucket and downloads |
| `LANG`, and all that begin with `LC_` | Text of the programs that a daemon starts |
| `RUST_LOG`, `MALLOC_ARENA_MAX`, `KLEYA_ALLOW_REVISION_MISMATCH` | How the daemon runs |
| `KLEYA_AWS_ENDPOINT_URL` | `kleya-node-aws`, which `kleyad` starts for [`enrollment-seal`](nodes/specs/05-compute-provider-plugins.md#wire-protocol-node-providerv1) |
| All that begin with `AWS_`, without those whose names have `KEY`, `PASSPHRASE`, `PASSWORD`, `SECRET` or `TOKEN` in them | The AWS SDK in `kleya-spaced` and in `kleya-node-aws`. It gets new settings with new versions, so this is no list of names |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and its other name `SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_CONTAINER_AUTHORIZATION_TOKEN`, `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, `AWS_WEB_IDENTITY_TOKEN_FILE` | The login of the AWS SDK. `AWS_BEARER_TOKEN_BEDROCK`, for example, is not in the list |
| `AWS_VAULT_KEYCHAIN_NAME` | `aws-vault` as a `credential_process`. It is the name of a keychain, and no secret |

- **Credentials of AWS are passed on, also those from `--preset aws`.** `kleya-spaced` reaches the bucket with them. Without them it would say that it has no login, or silently use another one, such as that of the instance. Those of the preset are always temporary, so AWS ends them, whoever still has them. The error of the store then says that they come from the environment in which `kleya-spaced` was started, and what to do.
- **A `credential_process` that needs another variable**, such as an address of a vault, gives no credentials, and neither does one that is only in a directory that the daemon leaves out of its `PATH`. The error of the store names the profile, says what a daemon runs the program without, and repeats what the program has said.
- **A secret inside a variable of the list is passed on**, such as the password in the URL of a proxy. The daemon cannot reach the network without it.
- **`kleya-spaced worker`** gets the whole environment of `kleya`. It ends with the command.
- **On a Node**, systemd starts all daemons, each with the few variables of its unit. `kleya` in a program there can still start a `kleya-spaced` for a Space that is mounted by hand, by the same rule.
- **A restart keeps the environment.** `kleyad` replaces itself in an update by `exec`, with the environment that it was started with. A daemon that an earlier `kleya` has started therefore keeps what it got until it is stopped.

## Secrets for MCP servers on this machine

`kleya library use` can allow the servers of a Library to get stored secrets whenever a harness on this machine starts them, and `kleya library run` for as long as one harness runs. [Library on This Machine](cli/specs/04-local-library.md#credentials-for-mcp-servers) has the questions, the permission and what gets no secret.

This permission is no [approval in advance](#approval-in-advance), and an approval does not replace it. It allows no delivery to another host, is kept with the set and not below `creds/`, and has no end in time. It ends when the set is removed or the server is changed. It is the only consent that covers every start of a program from then on. No daemon holds the value, so there is no copy to wipe, and `kleya creds status` lists no delivery.

On macOS, `kleya library start-server` never lets the Keychain ask. After an update of `kleya`, `kleya library status` on a terminal finds out that it would, and lets macOS ask there.

## Limits and exit codes of stored secrets

| Limit | Value | Meaning |
|---|---|---|
| `SECRET_BYTES_MAX` | 8,192 | Characters of one value |
| `SECRETS_MAX` | 64 | Stored secrets |
| `PRESETS_MAX` | 16 | Secrets for one command |
| `SECRET_COPY_HOURS` | 24 | Life of a copy in a daemon without `--ttl-hours`, and the longest under an approval |
| `SECRET_COPY_HOURS_MAX` | 168 | Longest `--ttl-hours`. The shortest is 1 |
| `APPROVAL_HOURS` | 12 | Length of an approval without `--hours` |
| `APPROVAL_HOURS_MAX` | 168 | Longest approval. The shortest is 1 hour |
| `APPROVAL_PROMPT_SECONDS` | 60 | Wait for the answer to `approve` |
| `DELIVERIES_BYTES_MAX` | 67,108,864 | Size at which `deliveries.jsonl` takes no more entries |
| `RUN_CREDENTIALS_SECONDS` | 60 | How long `kleya-noded` waits for the request that names a packet |
| `RUN_CREDENTIALS_MAX` | 16 | Packets that wait in `kleya-noded` |
| `RUN_CREDENTIALS_BYTES_MAX` | 32,768 | Serialized packet of a run |

If nobody can be asked, stderr has the reason and the command that helps. It ends with `No program was started`, `Nothing was sent` or `Nothing was launched`, whichever is true, and with what the operator can do:

```text
npm (8c11d0e2a97b3f46) was not sent to node 'dev-2' (i-0123456789abcdef0): its approval ended at 2026-12-27 06:30 UTC. No program was started. The operator can give a new one at a terminal: kleya creds approve npm
```

A reason that no approval changes, such as a Node that was enrolled by hand or a long `--ttl-hours`, is named first, and then the message has no `approve` command: the operator repeats the command at a terminal.

| Situation | Exit |
|---|---|
| Nobody can be asked, and there is no approval, or it has ended, is for another value, does not cover this Node, source, MCP servers or `--ttl-hours`, or the clock was set back | `10` |
| A question that was declined, interrupted or, for `approve`, not answered in time, also the hidden one for the value; `approve` without a terminal | `10` |
| `approve` on a Node, for a name that is not stored or that a plugin or binding supplies, or without a name; `--hours` outside its range or with `--end`; a secret that was stored again or removed, or a clock that was set back or passed the end, while the question of `approve` waited | `2` |
| A name without a source; a name, variable or value that is not allowed; two secrets for one variable or two logins; a grant that has ended; more than a limit allows; `store` on a Node; `kleya launch --preset` without a job and a shell | `2` |
| A file that is not used, as described under **Storage** and [Deliveries](#deliveries-of-stored-secrets) | `2` |
| A secret or an approval cannot be stored or deleted, or a delivery cannot be recorded or sent; a Node that does not take a packet, or no longer has it when the program is to start | `74` |
| Interrupted after the question, while the command waits for the Node or the program | `130` |

## Profile and region resolution

AWS profile, region, STS account verification, and the checks of the enrollment key and instance profile for compute provisioning live exclusively inside `kleya-node-aws` (receiving optional `--region` / `--profile` pass-through context and `[providers.aws]` config from `kleya`), while `kleya-auth-aws` isolates `aws-sso` session grants completely from provisioning profiles. Remote Nodes running `kleya-enroll-aws` use their own workload identity (IMDSv2 + KMS `Decrypt`) and never receive operator credentials.

## Browser-based login

Authentication stays outside Kleya for AWS and all future providers (on 2026-05-19 the operator withdrew `kleya sso login` / `logout` / `status`). `kleya-node-aws` enables native `aws login` (`LoginCredentialsProvider`) and `aws sso login` cached sessions through `aws-config`; `kleya-auth-aws` consumes cached IAM Identity Center sessions via `aws-config`'s `sso` feature. Kleya does not initiate device authorization, open a browser, manage its own token cache, or expose a login-specific exit code. It only takes care that its programs do not [damage the file](#the-file-with-the-aws-login) that the AWS tools share. The only secrets of the operator that it keeps are the [stored ones](#stored-secrets), which the operator pastes and Kleya neither obtains nor renews.

## The file with the AWS login

The AWS CLI and every SDK renew a login in its file, and they write the file in place. Two of them at the same moment can leave the end of one text behind the other. There are two such files, and Kleya treats them alike:

| | `aws sso login` | `aws login` |
|---|---|---|
| Profile | With an `[sso-session]` | With a `login_session` |
| File | `~/.aws/sso/cache/<hash>.json`, with the SHA-1 of the name of the session | `~/.aws/login/cache/<hash>.json`, with the SHA-256 of the `login_session`. `AWS_LOGIN_CACHE_DIRECTORY` names another directory |
| Life of a login | An hour, as a rule | 15 minutes |
| No lock if it lasts for more than | `AWS_LOGIN_RENEW_SECONDS` (600) | `AWS_CONSOLE_RENEW_SECONDS` (360) |
| A whole login has | `accessToken` and `expiresAt` | `accessToken` with `accessKeyId`, `secretAccessKey`, `sessionToken`, `accountId` and `expiresAt` in it, `refreshToken`, `clientId` and `dpopKey`, the key with which the renewal is signed |
| Command that replaces it | `aws sso login --sso-session NAME` | `aws login --profile NAME` |
| Used by | `kleya`, `kleya-node-aws`, `kleya-spaced` | `kleya-node-aws`, `kleya-spaced` |

A login of `aws sso login` without an `[sso-session]` is never renewed, and one that is not there needs no care: without the file, a program takes no lock.

**One at a time.** Before a program of Kleya asks the SDK for the credentials of such a profile, it reads the file. If that is whole and the login lasts for longer than the table says, the SDK will not renew it, and the program takes no lock. Many commands at once therefore do not wait for each other. Otherwise the program takes an exclusive lock on `kleya.lock` in the same directory, reads the file again, and holds the lock until the SDK has answered, unless the login has been renewed meanwhile. The first one renews the login. The next one finds the renewed login in the file and writes nothing. A program waits at most `AWS_LOGIN_LOCK_SECONDS` (5) in all for the lock and then goes on without it, so that one that hangs does not stop the others. It also goes on without it if the lock file cannot be made, and never creates the directory. In `kleya-node-aws` and `kleya-spaced`, lock, repair and request together may take `AWS_CREDENTIALS_SECONDS` (30).

**Repair.** The AWS CLI and other programs do not know the lock. So a program also takes the lock, if need be a second time, if the file is damaged, looks at it before it asks the SDK, and again afterwards. If the SDK has failed and the file was repaired or written anew meanwhile, the program asks once more: the SDK can have read the moment in which the file was empty. The file is damaged if it does not hold exactly one JSON object. Then the program waits `AWS_LOGIN_RECHECK_MS` (200), because another one may be writing, and reads it again. If the text is the same as before and begins with a whole login, the program writes that object to a new file beside it with mode `0600`, syncs it, looks once more that the damaged one has not changed, and renames the new file over it. The new file is `<hash>.<random>.kleya`, so two repairs at once do not meet in one file. If a program was killed before the rename, the next one that repairs this login under the lock removes what it left. One line on stderr or in the log says that this was done. It names the file and nothing of its content.

**Damaged for good.** If the file is still not one JSON object, for example because it is empty or was cut off, nothing is changed. If the SDK then has no credentials, the command fails, says that the file with the AWS login is damaged, names it, and names the command that replaces it.

**Bounds.** A file of more than `AWS_LOGIN_BYTES_MAX` (64 KiB), a link and a file of another user are neither read for this nor repaired. The SDK then does what it would have done.

## Failure surface

Failed auth or provisioning provider calls surface as [Adapter or PluginFailed](07-error-model.md) (status 70), invalid selectors, mismatched identities or a [damaged login](#the-file-with-the-aws-login) of a session as `ConfigInvalid` (2), consent that was refused, or that nobody could give and no [approval](#approval-in-advance) replaces, as `UserAborted` (10), and helper spawn/timeout/I/O failures, helper output over the 128 KiB limit, and an external provider's reply that is not the expected JSON record as `Io` (74).

## Assumptions and open questions

**Assumptions**

- The selected external auth tool or SDK environment supplies valid cached sessions and permissions for the requested operation.
- The object at the start of a damaged file is a login that AWS has issued, because each program writes only what it was given. If it has ended already, the SDK renews it or asks for a new login as usual.
- The AWS CLI and other SDKs go on writing in place. A lock that they respect does not exist, so Kleya's programs lock among themselves and repair what the others do.

**Decisions**

- *Credential ownership.* **Enable native session consumption only, with exceptions.** External tools and SDK chains handle login and refresh while Kleya enforces explicit consent and scoping. The exceptions are the secrets that the operator stores, because subscriptions of coding agents, registries and many other services offer no session that a tool could hand over.
- *Approval in advance.* **By secret and value, for all Nodes that this machine launched, with an end.** Naming single Nodes would not help, because the Node that replaces a lost one has no name yet. The enrollment `secret` in the binding is what tells a launched Node from any other machine.
- *A lock beside the file with the AWS login.* **In the directory of the AWS tools, only for a login that ends soon, and for five seconds at most.** Every program of Kleya that uses the file then finds the same lock, many launches at once do not wait for each other, and one program that hangs stops nobody.
- *The login of `aws login`.* **It gets the same lock, check and repair.** The AWS CLI and the SDK write its file in place too, and every 10 minutes instead of every hour. AWS describes the renewal as repeatable: the same `refreshToken` gives consistent results for as long as it is valid. So a repair that brings back the text of one of two programs loses no login.
- *Six minutes for `aws login`, and not ten.* **With ten, programs would take turns for half of the time between two renewals.** The SDK renews 5 minutes before the end, so one minute is left for a clock that jumps and a slow start.
- *Isolate `kleya-auth-aws` from `kleya-node-aws`.* **Link only AWS SSO + STS inside `kleya` while keeping EC2/SSM/IAM/KMS inside `kleya-node-aws`.** Prevents operator CLI installs from pulling in compute provisioning SDKs.

**Open questions**

- (None at this stage.)
