# Troubleshooting

Search this page for the text of the message that you got: most headings are the messages themselves. The [exit code](cli-reference.md#exit-codes) also tells you what kind of problem it is.

These come up most often:

| What you see | Go to |
|---|---|
| A Node does not answer | [Node did not answer](#node--did-not-answer-within-30-s-exit-74) |
| A launch fails, or the Node is not ready | [Exit `8` and `6`](#bootstrap-readiness-timeout-exit-8-or-launch-wait-timeout-exit-6), [`secret enrollment needs`](#secret-enrollment-needs--exit-2), [no capacity or quota](#no-capacity-exit-71-or-quota-reached-exit-72) |
| After an update, a Node has another version | [Revision mismatch](#revision-mismatch-between-kleya-and-kleya-noded-exit-74) |
| `this host is outdated` for a Space | [A newer Kleya uses the Space](#this-host-is-outdated-the-space-is-used-with-a-newer-kleya) |
| `the AWS login has expired` for a Space | [Nothing complete from its bucket](#nothing-complete-from-its-bucket-since-) |
| `the file with the AWS login is damaged` | [What damages it, and what helps](#the-file-with-the-aws-login-is-damaged) |
| `not a git repository` in a workspace, or `The target repo already exists` | [The workspace has no checkout yet](#the-target-repo-already-exists-or-not-a-git-repository) |
| A Space cannot be mounted | [Mounting a Space](#mounting-a-space-macos-and-linux) |
| `space 'NAME' is not mounted on this host` | [Exit `74`](#space-name-is-not-mounted-on-this-host-exit-74) |
| A Space is not there any more | [A Space is no longer mounted](#a-space-is-no-longer-mounted) |
| A workspace is read-only, or exit `75` | [Another machine has your workspace](#exit-code-75-leasefenced-recovery) |

For more detail, repeat the command with `-v` or `-vv`. The messages go to stderr.

## `kleyad` and its sockets

### `local kleyad did not become ready` or unreachable `kleyad.sock` (exit `74`)

1. Check daemon status and binary location:
   ```bash
   kleya daemon status
   kleya config show
   ```
2. Look whether `kleyad` is in the same directory as `kleya`, or in the `bin_dir` of the configuration, and whether it passes the [trust checks](#trusted-bin_dir-and-plugin-permission-errors).
3. Start `kleyad` by hand to see its messages:
   ```bash
   kleyad -v serve
   ```
4. If an older `kleyad` still runs, stop it:
   ```bash
   kleya daemon stop
   ```
5. If `kleyad serve` reports `cannot read trust record <FILE>`, restore that file from a backup or delete it. `kleyad` does not start without it, because it could not tell which Node to refuse. If the Node of that record had been revoked, run `kleya node revoke` for it again before anything else.

The error also gives the exit status of a `kleyad` that stopped at once.

### `kleyad` on a Node restarted with `oom-kill`

`kleyad.service` may use at most half of the Node's memory. If `journalctl -u kleyad` contains `Failed with result 'oom-kill'`, `kleyad` exceeded that limit, and systemd started it again after five seconds. `systemctl show kleyad -p Result -p NRestarts` shows `Result=oom-kill` only until then, and afterwards the number of restarts. Open connections were lost, and mounted Spaces kept running. Transfers that a slow reader holds up use the most memory, up to 136 MiB for each connection. On a small instance, run fewer of them at once or choose a larger instance type.

### All programs on a Node ended at once

If `journalctl -u kleya-noded` contains `Failed with result 'oom-kill'`, memory ran out and systemd stopped `kleya-noded` with every program that it had started. A Node launched with this version gives each session [a limit of its own](nodes.md#memory), so only the session that uses too much loses a process. [Add the units](nodes.md#nodes-that-you-set-up-or-launched-earlier) to an older Node or one that you set up yourself.

### `cannot accept a local client; trying again`

A daemon logs this warning when it cannot accept a connection on one of its local sockets, and tries again within a second. Existing sessions are not affected. If it repeats, the process has most likely run out of file descriptors. Compare `ls /proc/<PID>/fd | wc -l` with `grep 'open files' /proc/<PID>/limits` on Linux, or `lsof -p <PID> | wc -l` with `launchctl limit maxfiles` on macOS. Then raise the limit (`LimitNOFILE=` in a systemd unit, `ulimit -n` in a shell) and restart the daemon.

### `a local client has stopped reading; closing its connection`

`kleyad` logs this warning when a capability daemon or a `kleya` command has taken none of its messages for 30 seconds. A daemon that was only suspended registers again when it continues. If the warning repeats, check whether `kleya-noded` or `kleya-spaced` is stopped or overloaded, for example with `ps -o pid,stat,pcpu,args -C kleya-noded,kleya-spaced`.

### Long `$HOME` paths and automatic `SUN_LEN` fallback

Unix domain socket paths are capped at **103 bytes on macOS** and **107 bytes on Linux**. If `$HOME/.config/kleya/run/kleyad-streams.sock` (or `$XDG_RUNTIME_DIR/kleya/...`) would exceed that limit, Kleya automatically falls back to `/tmp/kleya-<uid>/` (mode `0700`, owned by your UID, non-symlink).

- If `/tmp/kleya-<uid>` already exists with the wrong owner, wrong permissions (e.g. `0755`), or is a symlink, Kleya refuses to use it with exit `74`. Fix permissions with `chmod 0700 /tmp/kleya-$(id -u)` (or remove the stale symlink).
- To pin a short runtime directory explicitly, export `KLEYA_RUNTIME_DIR=/tmp/kleya-run` (mode `0700`). `kleya` passes it on to the `kleyad` and `kleya-spaced` that it starts. Daemons that you start yourself need `--run-dir /tmp/kleya-run`.
- Note that `$XDG_RUNTIME_DIR` is ignored unless it is an existing, non-symlink, mode `0700` directory owned by your effective UID.

### `kleya` on a Node shows every capability as stopped

The daemons of a Node use `/run/kleya`. Programs started with `kleya node exec`, `node harness`, `node apply` or `kleya connect` get `KLEYA_RUNTIME_DIR` with that path. An SSH session or a program started in another way does not, and `kleya` then looks for daemons of its own, for example in `~/.config/kleya/run`. Set it there by hand:

```bash
export KLEYA_RUNTIME_DIR=/run/kleya
```

A Node whose `kleya-noded` is older than this behavior needs the same line, or `kleya node update <HANDLE>`.

### `program '...' not found in ...` (exit `74`)

The Node has no such program in the directories that the message lists. These are not the ones of your login shell: `~/.zshrc` and `~/.profile` do not count. Install the program into `~/.local/bin` on the Node, for example with a job, or give its full path. A Node that was launched with an earlier release has no Codex. On a newer one, look for `Codex was not installed` in the log of its first boot:

```bash
kleya node exec dev -- sudo grep 'kleya: warning' /var/log/cloud-init-output.log
```

**`node`, `npm` or `npx`:** A Node that was launched with an earlier release has them only in an interactive `bash`, from nvm. If the first boot of a newer one could not install them, its log has `Node.js was not installed`. In both cases:

```bash
kleya node update dev
kleya node exec dev -- sh -c 'curl -fsSL https://mise.run | sh && ~/.local/bin/mise use -g node@24 && ~/.local/bin/mise settings shims.untrusted_config=skip && ~/.local/bin/mise settings node.compile=false'
```

nvm stays, and its Node.js still comes first in an interactive `bash`. To remove it, delete `~/.nvm` and the lines with `NVM_DIR` in `~/.bashrc`.

### `the kleyad of this Node does not answer` (exit `74`)

With `KLEYA_RUNTIME_DIR=/run/kleya`, `kleya` uses the `kleyad` that systemd runs. It never starts one of its own there, which would cut the Node off from the paired machine. It waits up to 10 seconds for a restart, and then fails. `systemctl status kleyad` shows the reason, and `sudo systemctl restart kleyad` starts it again.

### Revision mismatch between `kleya` and `kleya-noded` (exit `74`)

`kleya` verifies that `kleyad` and `kleya-noded` on the paired Node match its build revision before running Node operations. The error names both revisions, also with a Node of v0.1.0-rc.8:

```text
kleya-noded on i-0123456789abcdef0 runs revision 6f5e4d3c2b1a and this kleya is 0a1b2c3d4e5f; run: kleya node update i-0123456789abcdef0
```

`kleya launch` pairs with such a Node and then ends with this error instead of waiting for it. If the local `kleyad` still runs another revision, for example because it was busy during `kleya update`, the launch asks for `kleya daemon stop` before it starts a Node. The Node keeps running. Older releases of `kleya` say `io: unexpected end of file` instead. After updating or rebuilding `kleya`, push the matching binaries:

```bash
kleya node update <HANDLE>
# Or with locally built Linux binaries:
kleya node update <HANDLE> \
  --core-binary ./target/aarch64-unknown-linux-gnu/release/kleyad \
  --binary ./target/aarch64-unknown-linux-gnu/release/kleya-noded
```

| `kleya node update` says | Cause | Fix |
|---|---|---|
| `the local kleyad runs revision ...` | The daemon of the previous `kleya` is still running on your workstation | `kleya daemon stop`, then run the update again |
| `the Node refused the pushed kleyad: ...` | The file is not intact, is built for another architecture or reports another revision. Nothing changed on the Node | Pass a file built for the Node from the same commit as `kleya` |
| `the Node refused the pushed ...: another pushed binary is still being installed` | An earlier update, perhaps one you interrupted, has not ended on the Node | Wait two minutes, then run the update again |
| `the Node refused the pushed kleya-noded: ... rolled back` | The new `kleya-noded` did not start or register. The previous one runs again | Read `journalctl -u kleya-noded` on the Node, then run the update again |
| `... is running but was not restarted ...: sudo: a password is required` | `kleyad` may not restart the service. The previous binary is back in place, and `kleyad` itself is updated | [Add the sudo rule](nodes.md#letting-kleyad-restart-services) on the Node, then run the update again |
| `kleya-noded.service is NOT running, start it on that host ...` or `... may not be running ...` | The service could not be started again. The message also says which binary is in place | Run the update again with a working `kleya-noded`, which also starts the service. If that fails too, run `sudo systemctl restart kleya-noded` on the Node and read `journalctl -u kleya-noded`. `kleya` cannot open a shell there while the service is stopped, so use your provider's console |
| `... it last announced revision <OLD>` | The new `kleyad` stopped or was not confirmed, and the Node restored the previous one | Read `journalctl -u kleyad` on the Node, then run the update again |
| `... it did not return` | The Node is unreachable, or `kleyad` runs there without a supervisor and is stopped | Start `kleyad` on the host. If `kleyad.pending` still exists beside it, first [put `kleyad.previous` back](nodes.md#updating-revoking-and-terminating-nodes) |

A Node too old to complete the handshake of this `kleya` cannot be updated remotely. The command then fails before it pushes anything. Relaunch the Node, or replace `kleyad` on the host.

`kleya cap enable` and `kleya cap disable` with `--node` fail with `cannot enable ...` or `cannot stop ...; run on that host: sudo systemctl ...` if `kleyad` may not make that change. On a launched Node it may only restart services. Run the command that the message names on the Node. `kleya-spaced is not installed on that host` means that no binary was pushed for `spaces`. stderr says why.

For temporary development testing against an older Node, you may set `KLEYA_ALLOW_REVISION_MISMATCH=1`, though mismatched wire revisions may not understand each other. The local `kleyad` reads it when it starts, so run `kleya daemon stop` first.

## Trusted `bin_dir` and plugin permission errors

Kleya refuses to execute `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-*`, `kleya-enroll-*`, or `kleya-auth-*` if any trust check fails:

| Error message | Cause | Fix |
|---|---|---|
| `trusted bin_dir must be owned by user or root and not group/world-writable` | `bin_dir` has group/world write bits (e.g. `0775` or `0777`) or another owner | `chmod 0755 <bin_dir>` (or `0700`) and ensure owner is you or `root` |
| `trusted bin_dir must be a non-symlink directory` | `bin_dir` itself is a symlink | Set `capabilities.bin_dir` in `config.toml` to the real canonical directory path |
| `trusted executable must be a non-symlink regular file` | The binary inside `bin_dir` is a symlink (common with Homebrew/Nix symlinks) | Copy or install the real binary into a dedicated `bin_dir` (e.g. `~/.local/bin`) and configure `capabilities.bin_dir` |
| `trusted executable must be owned by user or root and not group/world-writable` | Binary mode has `g+w` or `o+w` | `chmod 0755 <bin_dir>/<binary>` |
| `kleyad binary not found in …` | Core daemon missing from `bin_dir` | Install it from the `kleya-daemon` archive or installer of your `kleya`'s release (see [Install](getting-started.md#2-install-kleya-and-kleyad)) |
| `compute provider plugin 'kleya-node-aws' is not installed` | Plugin missing from `bin_dir` | Run `kleya node provider enable aws` |
| `kleya-spaced is not installed` | Spaces daemon missing from `bin_dir` | Run `kleya cap enable spaces` |

### `the kleya-spaced worker was ended by SIGKILL` (exit `74`)

`kleya` runs `kleya-spaced` for a short task, and something ended it. On a Mac, this can happen if you copied a new `kleya-spaced` over the old one: macOS remembers the signature of the old file and ends the new program. Put it under a new name first, and then rename it:

```bash
cp ./target/release/kleya-spaced ~/.local/bin/kleya-spaced.new
mv ~/.local/bin/kleya-spaced.new ~/.local/bin/kleya-spaced
```

`kleya update` does this by itself. On Linux, look for `Out of memory` in the kernel log (`journalctl -k`).

## Stored secrets

### `NAME is not stored on this machine` (exit `2`)

`--preset` found no plugin, binding or stored secret of that name. The message has the command that stores it. Nothing was sent, also none of the other secrets of the command.

### `... was not sent to node ...` (exit `10`)

A command with `--preset`, and `kleya library creds sync`, asks before it sends, and there was no terminal to ask at: stdin and stderr must both be one. No option answers the question. The message says why no [approval in advance](credentials.md#approving-secrets-in-advance) covered the secret:

| Reason | What helps |
|---|---|
| It is not approved, its approval has ended, or is for another value because the secret was stored again | Run the `kleya creds approve` of the message at a terminal |
| The Node was enrolled by hand, or is this machine | Repeat the command at a terminal. An approval covers only Nodes that this machine launched and that enrolled by themselves |
| The copy would be kept for more than 24 hours | Use a shorter `--ttl-hours`, or repeat the command at a terminal |
| The approval is for programs, and the secret for the MCP servers of a Library, or the other way round | Run the `kleya creds approve` of the message at a terminal. It replaces the approval, so store the secret under two names if you need both |
| Somebody has changed files of the Library on the Node | Look at them with `kleya library status --node dev`. Attach the Library again with `--force`, or repeat the command at a terminal |
| An MCP server has changed since, or is not in the approval | Look at it with `kleya library check`. Then run the `kleya creds approve ... --library` of the message at a terminal |
| It comes from another source, such as `gh` or a plugin | Repeat the command at a terminal |
| The clock shows a time before the approval was given | Set the clock right, or approve again |
| The clock was set back while the command ran | Repeat the command |

### `credentials of this run are gone` (exit `74`)

The Node wipes secrets that no program has taken within a minute, for example after a break in the connection. No program was started. Repeat the command.

### `kleya-noded on this Node cannot take secrets for a program` (exit `74`)

You have allowed another version with `KLEYA_ALLOW_REVISION_MISMATCH=1`, and the one on the Node is too old for `--preset`. Nothing was sent. Run `kleya node update HANDLE`.

### A program does not have the secret of `--preset`

A start file of the shell on the Node, such as `~/.zshrc`, may set the same variable. With `kleya node terminal`, a terminal server that ran already keeps its old environment: end it on the Node, or use `kleya node harness --pty`.

### A file below `creds/` `is not used` (exit `2`)

The file or directory is a link, belongs to somebody else, can be read by others, or is damaged. For a secret, check who could have read it, and store it again with `kleya creds store`, which replaces the file. For `deliveries.jsonl`, run the `mv` command of the message. `kleya creds status` still reads the file under its new name. It goes on to exit `2` until you have repaired the file, for example with `chmod 600`.

### macOS asks whether `kleya` may use the item `dev.kleya.creds`

The Keychain asks when a `kleya` that did not store the secret reads it, for example after an update. If you have just updated `kleya`, choose **Always Allow**. Without a terminal, `kleya` does not let macOS ask, and exits `10`.

### `the Keychain did not give access` (exit `10`)

You chose **Deny**, or the Keychain is locked and macOS cannot ask, for example in an SSH session. Repeat the command in a terminal window on the Mac, or run `security unlock-keychain` first.

### `the Keychain has not deleted the item` (exit `74`)

`kleya creds store` and `remove` delete the old value first, also one that an earlier version of `kleya` has stored. macOS has kept it and does not say why. Run `security unlock-keychain` and repeat the command, or delete the item `dev.kleya.creds` with the name of the secret as its account in Keychain Access.

## `\u001b`, `\n` or similar in output

The value contains a control character or a bidirectional control, and `kleya` shows it instead of sending it to your terminal. Most often a tool put a line feed or a color code into a name or message. `--json` gives the exact value to a program.

If the text came from a Node, treat it as a warning sign. `kleyad` and `kleya-noded` remove control characters from their messages, so look at what else that Node does before you trust it.

An `invalid SpaceIpcResponse` (exit `74`) means that `kleya` cannot read what the `kleya-spaced` of a Space has sent. If the two are of [different builds](#kleya-spaced-of-space--is-of-build--exit-74), the message says so instead.

An `invalid NodeFrame` or `CoreFrame` (exit `74`) means that the other side broke the protocol. The message names it: update the local binary with `kleya update`, or a Node with [`kleya node update`](nodes.md#updating-revoking-and-terminating-nodes). If a current Node still sends one, do not trust it.

An `invalid NodeProviderResponse` comes from the provider plugin on your own host, such as `kleya-node-aws`. It is probably newer than your `kleya`, which then cannot read all of its answers. Run `kleya update`, which brings both to one version. Until then `kleya list` and `kleya terminate` can fail although the Nodes run.

## AWS EC2 & KMS enrollment errors

### A Node that a launch left pending

If you interrupt `kleya launch` before the Node has connected, the next command for this Node pairs with it. That needs the same access to your cloud account as the launch. Without it, the command says:

```text
this host could not prepare the pairing with Node 'i-0123456789abcdef0': plugin aws failed (enrollment-seal): ...
```

Repeat the command with the `--profile` and `--region` of the launch, for example `kleya --profile launch --region eu-west-1 node exec dev -- true`. Once this has worked, the Node is paired and you can leave them out. To always use them, set `profile` and `region` in `[providers.aws]`.

### `secret enrollment needs …` (exit `2`)

`kleya launch` defaults to `--enrollment secret`, which needs a KMS key and an instance profile in the account and region. Nothing was started. Either:
- Run the `kleya node provider setup aws` command from the message. It shows [a plan](aws-setup.md) and asks, **or**
- Launch with `--enrollment fingerprint`, and pair with `kleya node enroll <HANDLE> --fingerprint <64-HEX>`.

The variables `KLEYA_AWS_ENROLLMENT_*` of earlier versions have no effect any more. To go on using those resources, set `enrollment_key_arn` and `instance_profile_arn` in [`[providers.aws]`](configuration.md).

### `the plan has 1 conflict` in a setup (exit `2`)

A resource with a name that Kleya uses does not have Kleya's tags, or holds something else. Nothing was changed. The `conflict` line says what is wrong and which command resolves it. Hand a resource over to Kleya only if nothing else uses it.

For `s3-bucket`:

- `S3 refuses it to account …` means that another account has a bucket of this name, or that you may not read yours. With the rights [for a setup](aws-setup.md#to-set-up), it is the former. Make a bucket of your own and use `--space-access`.
- `its lifecycle rule … deletes objects by their age` and the like mean that somebody added a rule that would destroy a Space. Remove or disable that rule.

### `still has Nodes of kleya` in a teardown (exit `2`)

The region has a Node that is not terminated, also one that is stopped or shutting down, or a spot request that can start another one. Terminate each with the command from the message, and wait until `kleya list` shows it as `terminated`. For a spot request (`sir-…`), run the `aws ec2 cancel-spot-instance-requests` command from the message with its ID. A persistent request can start another Node after its instance was terminated.

If the message comes during a teardown, somebody launched a Node meanwhile. What was removed is gone, and that Node can lack its role.

### `instances that Kleya did not start` in a teardown (exit `2`)

Somebody gave an instance of their own the instance profile of the Nodes, at its launch or later. A teardown would take its role away, so nothing is removed. (A profile of that name without Kleya's tags is not Kleya's: it stays, and its instances stop nothing.) Ask its owner. If it needs no role, or gets another one, take the profile from it:

```bash
aws ec2 describe-iam-instance-profile-associations --region <REGION> \
  --filters Name=instance-id,Values=<ID> \
  --query 'IamInstanceProfileAssociations[].AssociationId' --output text
aws ec2 disassociate-iam-instance-profile --region <REGION> --association-id <ASSOCIATION>
```

If nobody needs the instance, terminate it with `aws ec2 terminate-instances`; `kleya terminate` refuses an instance without Kleya's tag. A stopped instance counts too. If a `sir-…` is named beside it, a persistent spot request of a former Node has started it: cancel that request first.

### `the plan has 1 conflict` in a teardown (exit `2`)

Nothing was removed. The `conflict` line says why:

- `somebody added the policy …`, `somebody attached a managed policy …` and `the instance profile … holds it too`: other people use the role. Ask them, and then run the command from the line.
- `it holds …, and kleya never empties a bucket`: see [Remove everything](aws-setup.md#remove-everything). Leave `--delete-space-bucket` out to remove the rest.
- `a newer kleya made it`: run `kleya update`.

### `waiting for security-group …` in a teardown

EC2 refuses to delete a group that something uses. An instance lets go of it some minutes after its end, and the command goes on by itself. If it does not, run the command from the message to see what uses the group. After 30 minutes the teardown ends with exit `6`; run it again later.

### `another setup works on it, or AWS has not finished an earlier change to it` (exit `2`)

Two setups ran at the same time, or a bucket of that name was deleted a short while ago. S3 can refuse the name for an hour or more. Run the command again later.

### A setup step failed (exit `70`, `74` or `2`)

What was made before stays, and the message names it. For `AccessDenied`, compare your rights with [those for a setup](aws-setup.md#to-set-up). Then run the command from the message, which does the rest.

### `the AWS credentials belong to account …` (exit `2`)

The command is pinned to another account by `--account` or `account_id`. Choose the right `--profile`.

### KMS / IAM preflight failures (exit `2` or `70`)

These concern only a key and a profile of your own, with `enrollment_key_arn` and `instance_profile_arn` in the configuration. Without them, run `kleya node provider setup aws`. The checks before a launch are:
- **Account or region mismatch:** The KMS key ARN must match `arn:<partition>:kms:<region>:<account>:key/<id>` for the active STS caller account and target region.
- **Key spec / usage:** The KMS key must be enabled, `SYMMETRIC_DEFAULT`, and `ENCRYPT_DECRYPT`.
- **Instance profile:** Must match `arn:<partition>:iam::<account>:instance-profile/...` and attach **exactly one** IAM role.
- **KMS Decrypt fails on the Node:** Confirm the role policy allows `kms:Decrypt` with `Condition` checking `kms:EncryptionContext:instance == "${ec2:SourceInstanceArn}"` and `kms:EncryptionContext:purpose == "kleya/enroll/1"`, and that the KMS key policy allows the role. Inspect logs on the Node via EC2 Serial Console / SSM with `journalctl -u kleyad -u kleya-noded`.

### Missing default VPC (exit `3`)

If no default VPC exists in the target region, either create one (`aws ec2 create-default-vpc --region <region>`) or set an explicit `subnet_id = "subnet-..."` under `[providers.aws]` in `~/.config/kleya/config.toml`.

### `kleya-service` security group rejected (exit `2`)

If a security group named `kleya-service` already exists in the VPC with any inbound rule (or missing unrestricted outbound IPv4 `0.0.0.0/0`), `kleya-node-aws` refuses to launch. Remove all inbound rules from `kleya-service` (or delete it so Kleya recreates it cleanly).

### `this kleya … is a development build` (exit `2`)

`kleya launch` gives a Node the binaries of the release that your `kleya` is. A `kleya` built from another commit, or from uncommitted changes, has no such release. Install a release, or [name binaries that you built from the same commit](nodes.md#binaries-on-first-boot).

If the launch exits `74` instead, the release could not be read. Check that `https://api.github.com` can be reached, and try again: GitHub also limits how often one address may ask.

### `kleya-node-aws could not read the request` (exit `2`)

The provider plugin is of another version than your `kleya`. Nothing was started. Run `kleya node provider update aws`. If you built `kleya` yourself, build `kleya-node-aws` from the same commit.

### The provider plugin `is probably of another version` (exit `74`)

The provider plugin is older or newer than your `kleya`. A launch finds this out before it starts anything. A `kleya` that is older than `kleya-node-aws` can get exit `2` and `this kleya names no backend for the launch` instead. If the message says that a Node may have been launched all the same, follow it. Run `kleya update`, which replaces both. Kleya does not publish plugins of others: get a version of yours that lists its `backends` ([wire contract](nodes.md#wire-contract)).

### `not certain which Node is called` (exit `70`)

The provider denied access to one of its backends, so a Node of the same name can be there. Nothing was done. Take the ID from `kleya list` and use it in place of the name, or get the missing permission. The lines above the message name the backend and the reason.

### `started the Node ... on the backend` or `was asked for a plan only and started the Node` (exit `74`)

The provider plugin did not do what it was asked for, and a Node runs and may cost money. End it with the command from the message, and tell the author of the plugin. `kleya-node-aws` does neither.

### `does not know the backend` (exit `2`)

`--backend`, or `backend` in `[providers.aws]`, names a backend that the plugin does not have. The message lists those that it has, and nothing was started. `kleya-node-aws` has only `ec2`, so you can leave the setting out.

### No capacity (exit `71`) or quota reached (exit `72`)

Nothing was started in either case. The message names the instance type, market, region and zone, and what AWS said.

- **Exit `71` (`CapacityUnavailable`):** AWS has no room for this request now, or the subnet has no free address. Try again later, choose another `--instance-type`, pass `--market on-demand`, or set `subnet_id` to a subnet in another zone. `kleya` never tries another zone, size or market by itself. After `SpotMaxPriceTooLow` the spot request can stay open and start an instance later: run the command from the message to look for it, and cancel it.
- **Exit `72` (`QuotaExceeded`):** Your account has reached a limit, and repeating does not help. Terminate Nodes that you do not need, choose a smaller type, or ask for an increase of the quota in the message in Service Quotas for EC2: `L-1216C47A` for on-demand and `L-34B43A08` for spot instances of the standard families (A, C, D, H, I, M, R, T, Z).

### A Node "was not terminated" because of its spot request (exit `2` or `70`)

`kleya terminate` cancels the spot request of a Node before it terminates the instance. AWS would otherwise answer the end of a `persistent` spot Node with a new instance. If the request cannot be read or cancelled, the Node goes on running and costing money:

- **`UnauthorizedOperation`:** Allow `ec2:DescribeSpotInstanceRequests` and `ec2:CancelSpotInstanceRequests`, and repeat the command.
- **The request lacks the tag `kleya:managed=true`:** An earlier version of Kleya made it, or somebody else did. If it is yours, run the `aws ec2 create-tags` command from the message, and repeat `kleya terminate`.
- **The request had already started another instance:** The Node is gone, but the instance that the message names still costs money. If you do not need it, run the command from the message. That is an `aws ec2` command if the instance lacks Kleya's tags, because `kleya terminate` refuses it then (exit `9`). Afterwards repeat `kleya terminate` for the Node, which also removes its record on this host.

### A handle finds no Node (exit `3` or `70`)

A handle is an ID or an exact name: `dev*`, `Dev` and `dev` are three different names. Take the ID or the name from `kleya list`. On AWS, a Node whose name looks like an instance ID (`i-` and at least 8 hexadecimal digits) is found only by its own ID.

If stderr says `i-... had this name and has ended`, the Node was terminated. AWS still lists it for about an hour, as `Terminating` or `Terminated`, but its name no longer finds it. Its ID does.

Exit `70` can mean that the provider did not say whether the handle is an ID, for example because AWS throttled the request. Nothing was done. Repeat the command. `kleya` does not go on to look for a Node of that name, because that could be the wrong one.

### `kleya terminate` keeps the record of a Node (exit `3`)

The provider does not know the machine, but that does not prove that it is gone. stderr says what is missing:

- **`the record of 'dev' is for ..., and the provider looked in ...`:** Repeat the command with the `--region` and `--profile` of the launch. The Node may still run there.
- **`was written less than 10 min ago`:** AWS can take minutes to show a new instance. Repeat the command later.
- **`the provider did not say in which account it looked`:** On AWS, check your login with `aws sts get-caller-identity`. If the message also says `at the endpoint that is configured in place of AWS`, that endpoint knows nothing about the Nodes in your account. Look for `endpoint_url` in the configuration of `kleya` and in your AWS profile, and for `KLEYA_AWS_ENDPOINT_URL` and `AWS_ENDPOINT_URL*` in the environment, and repeat the command without it. With a private endpoint that you cannot do without, the record stays. A plugin that is older than your `kleya` never says where it looked: run `kleya node provider update aws`. The plugin of another provider may not support this.
- **`was enrolled by hand`:** No provider can end the Node or say that it is gone. If you no longer need it, run `kleya node revoke dev`. That cannot be undone.

A record that names only a region was made without an answer about the account, by an earlier version. `kleya terminate` removes it only while AWS still shows the instance, for about an hour after its end. Otherwise `kleya node revoke` takes the Node out of `kleya list` and `kleya status`.

### `nothing was started, because AWS did not say to which account` (exit `70`)

`kleya launch` needs to know the account, so that the record of the Node says where it is. Run `aws sts get-caller-identity` with the same profile. If your login has expired, log in again. If a policy denies `sts:GetCallerIdentity`, have it allowed.

### `the name 'dev' is taken` (exit `2`)

`kleya launch` starts no second Node with a name that is [in use](cli-reference.md#names-of-nodes). Choose another `--name`.

- **`is taken on this host by i-...`:** If you no longer need that Node, end it with the command from the message. If it is already gone, the same command removes its record. Use the `--region` and `--profile` of its launch.
- **`is taken on this host by a Node that was enrolled by hand`:** The name stays taken, also after `kleya node revoke`.
- **`is taken at aws by i-...`:** A Node in this account and region has the name. It can belong to somebody else.

### `has the form of the ID of a Node` (exit `2`)

`--name` looks like the ID of an EC2 instance, such as `i-0abc`. Somebody who means that instance could end your Node instead. Choose another name. Nothing was started.

### Bootstrap readiness timeout (exit `8`) or launch wait timeout (exit `6`)

- **Exit `6` (`LaunchWaitTimeout` / `NodeWaitTimeout`, 600s):** The instance started but did not reach `running` in time. Look at it with `kleya list`, and terminate it if you do not want to wait. A lack of capacity has its [own exit code](#no-capacity-exit-71-or-quota-reached-exit-72).
- **Exit `8` (`CloudInitFailed`):** The EC2 instance runs, but its bootstrap failed or did not end within 15 minutes. stderr has the reason:
  - `the Node is not ready: ...` comes from the Node. Read the log of its bootstrap with the command that `kleya` prints, `kleya node exec <HANDLE> --ignore-readiness -- sudo tail -n 50 /var/log/cloud-init-output.log`. `cloud-init failed in stage ...` does not pass by itself: fix the cause, terminate the Node and launch another. `SSH is not off: ...` means that `kleya-noded` refuses to work beside an SSH server.
  - `the Node did not connect within 15 min: ...` means that `kleyad` on the Node was never reached, so `kleya node exec` cannot reach it either. The log of the bootstrap is in the console output of the instance: `aws ec2 get-console-output --latest --output text --region <REGION> --instance-id <ID>`, which needs `ec2:GetConsoleOutput`. If your binaries have `s3://` URLs, look for `fatal error: An error occurred (403) when calling the HeadObject operation`. Then the role of the instance profile lacks [`s3:GetObject`](nodes.md#2-automatic-workload-enrollment---enrollment-secret-default) for them.

  Check that the instance has outbound internet/S3 access to download its binaries from `https://dl.kleya.dev`, and, if you name binaries in `[providers.aws.artifacts.*]`, that every `sha256` matches its file.

### A launch did not attach the Library (exit `2` or `74`)

Unless nothing was started, the Node runs, so do not launch again.

- **`the Node refused the Library '...'`** (exit `2`): the lines before it name what is in conflict. Rename or remove it on the Node, or change the Library, and then run the commands that `kleya` prints under `To go on`.
- **`the Node does not have the Library '...'`**: the launch ended before this step. Wait until the Node is ready, and run the commands below that line in their order.
- **`the Library '...' cannot be used`** (exit `2`): nothing was started. The Library is `default_library` in the file that the error names. Correct one of the two, or launch with `--no-library`.
- **Another reason, or an interrupt:** run the commands under `To go on`. If the Node has the Library already, `kleya library attach` changes nothing.
- **`the settings of --machine and the Library '...' exclude each other`** (exit `2`): nothing was started. The document manages a file that the Library writes to, or moves the directory of a harness with a variable such as `CODEX_HOME`. Remove that, or launch with `--no-library`.

### `Node '...' did not answer within 30 s` (exit `74`)

`kleyad` could not reach the Node. It may still be starting, for example shortly after a reboot, or it is stopped or has no network. The `kleya list` command in the message shows its state. After 3 seconds the command says `waiting for Node '...' to answer`. Repeat it when the Node runs; only `kleya launch` waits for longer.

### `the connection to Node '...' ended before the program did` (exit `74`)

The session ended without the program's exit status. If the message goes on with `aws says that the Node was terminated`, the Node is gone or stopped, and with `because the provider has taken its spot capacity back`, AWS needed the spot capacity. A terminated Node does not come back: launch another, with `--market on-demand` if the work must not be interrupted. A stopped one with `spot_type = "persistent"` is started again by AWS when there is room. Without such an addition, most often `kleyad` or `kleya-noded` restarted on the Node, for example during `kleya node update`, or the Node stopped or lost its network. The program was then ended too, and what it had done until then stays. `kleya status` shows whether the Node answers. If it does, read `journalctl -u kleyad -u kleya-noded` there before you start long work again: [a lack of memory](#all-programs-on-a-node-ended-at-once) can be the cause.

`node configure`, `node copy` and `node terminal` say `ended before it answered`. The Node may have carried out the request all the same, so check that before you repeat it.

### A Node is missing from `kleya list`

`kleya list` asks the provider about one region of one account. If it does not show a Node that you have paired, it says on stderr `paired, but not in this answer: dev (123456789012/us-west-1)`. Such a Node can still run and cost money. List its region with `kleya --region us-west-1 list`, or its account with the matching `--profile`. If it was ended without `kleya`, `kleya terminate dev` with that region and profile [removes its record](cli-reference.md#kleya-terminate). It asks first, and it asks before it ends a Node that still runs.

### `kleya status` says `did not answer`

The Node may be starting, stopped or gone. The other lines are complete all the same.

- If its provider still lists it, start it or wait. `kleya list --provider aws` shows its state.
- If it was ended without `kleya`, for example a spot instance that was taken back, remove its record with `kleya terminate dev-3` and the `--region` and `--profile` of its launch. For a Node that you enrolled by hand, use `kleya node revoke dev-3`, which cannot be undone. Until then, `kleya status` exits with `74` or `1`.
- `does not accept this host` means that the Node is paired with another machine, or no longer with this one. Pair it again with [`kleya node enroll`](cli-reference.md#kleya-node-enroll).

### `kleya status` says `how full its disk and memory are`

The Node answered and its `kleya-noded` did not, or not in time. Everything else in the output counts. Run `kleya status dev` again. If it stays so, look at the log of the daemon with `kleya node exec dev -- journalctl -u kleya-noded -n 50`. That command needs the same daemon. If it does not answer either, the daemon or the whole Node hangs: use the console of your provider, or another login that you have there, and run `sudo systemctl restart kleya-noded`. This ends the programs that `kleya` has started on the Node.

If only `how full its volumes are` is unknown, a disk of the Node does not answer, for example a network disk whose server is gone. `kleya node exec dev -- df` shows which one, or waits for it too.

### LAN / loopback peer dialing

When testing or running Nodes on a private network without public iroh discovery/relays, supply direct address hints:

```bash
KLEYA_PEER_DIRECT_ADDRS=192.168.1.50:51820 kleya connect my-box
```

## Mounting a Space (macOS and Linux)

### Linux (`mount -t nfs`)

- **Missing `mount.nfs`:** Install `nfs-utils` (AL2023/RHEL/Fedora: `sudo dnf install -y nfs-utils`; Debian/Ubuntu: `sudo apt-get install -y nfs-common`).
- **Non-root passwordless sudo:** `kleya-spaced` runs `sudo -n mount -t nfs ...` and `sudo -n umount ...`. If this fails with `a password is required`, allow your user to run `mount` and `umount` without a password. It also runs `sudo -n tee /sys/fs/nfs/<DEVICE>/shutdown` before it removes a mount by force, so that no program keeps waiting for it. Without the right to do that, it tells you if one [still does](#programs-or-sync-hang-after-a-space-was-unmounted-by-force).
- **Unresponsive stale mount after a crash:** If `kleya-spaced` was killed, its mount stays without a server, and programs that use it hang. `kleya space mount` removes that mount and [goes on with your edits](spaces.md#what-stays-on-a-host). If it fails with `an earlier mount of space '<NAME>' is still at ...`, or because a program still answers at the address of its server, run the command that the message names and mount again.

### macOS (`mount_nfs`)

- You need not install anything: macOS has what a mount needs.
- Spotlight does not index a Space, and the Finder does not show it as a disk.
- If `kleya-spaced` was killed, its mount stays without a server. Close shells and editors inside `~/space/<NAME>` and run `kleya space mount` again, which removes the old mount first and can take 10 seconds longer for that. If it says that an earlier mount is still there, run `umount -f ~/space/<NAME>` and mount again.
- **Reading a file fails with an I/O error after 15 seconds:** This machine does not have the file yet, and reaches neither the bucket nor a host that has it. Restore the connection and repeat it. Right after mounting a large Space, a read can wait for longer, because `kleya-spaced` is still [finding out where the contents are](spaces.md#where-file-contents-come-from).

### `space 'NAME' is not mounted on this host` (exit `74`)

No `kleya-spaced` serves the Space here. The message names the command that mounts it. If it also says that this host has no settings for the Space, check the name: the settings are in `<NAME>.json` in `~/.config/kleya/spaces/` on the machine where the Space was made. A Node has no such file, and gets the Space with `kleya space attach` from that machine.

### `this machine cannot mount a Space`

`kleya space mount` exits with status 2 and signs no grant if a mount can never succeed on this Linux machine. The message gives the reason:

- **`the host does not allow CAP_SYS_ADMIN`** or **`Operation not permitted`:** you are in a container or a user namespace. Mount the Space on its host instead. There is also a [local copy](spaces.md#a-node-that-cannot-mount-a-local-copy), which is a preview for tests.
- **`the host does not allow new privileges (NoNewPrivs)`:** `kleya-spaced` was started from a sandbox, in which `sudo` does not work. Start it from an ordinary shell.
- **`Protocol not supported`:** the kernel has no NFSv3 client. Some distributions have it in a separate package of kernel modules.

`kleya-spaced` keeps this answer as long as it runs. Once you have removed the cause, run `kleya space daemon stop <SPACE>` and mount again.

### Programs or `sync` hang after a Space was unmounted by force

If a program still had files of the Space open, Linux can go on waiting for the mount on its behalf. The program then cannot be killed, and every `sync` on the host hangs. Kleya prevents this if it may. If it could not, `kleya space unmount`, `mount` and `status` say `programs still use files of the mount that was removed from ...` with the command that ends the wait:

```bash
echo 1 | sudo tee /sys/fs/nfs/<DEVICE>/shutdown
```

Take `<DEVICE>` from the message, and run it only while `kleya space status` still shows the message, because Linux gives the number to another mount later. The programs get an I/O error for what they had not saved. Before Linux 6.5 there is no such file, for example on Amazon Linux 2023 with its 6.1 kernel. Close or kill the programs, and restart the host if they do not end.

### `Permission denied` under `sudo` or from a root service

Only the user who mounted a Space can use its files. Root is refused like any other user, so `sudo` commands, backup agents and indexers that run as root fail inside the mount. Run the command as yourself. If a root service needs a file, copy it out of the mount first.

### `No space left on device` inside a Space

The disk that holds the Space's local store is full, even without the [chunk cache](spaces.md#chunk-cache-and-disk-space), which makes room by itself. Edits that are not in the bucket yet need this space. Files that are stored there have made room as well. If `kleya space status` shows a workspace as `failing`, its edits cannot be uploaded and keep their space: fix the cause that it names. Nothing that was written before is lost, and remote files can still be read.

Remove files in the Space, or free space elsewhere on the disk. The Space keeps 32 MiB of the disk so that files can be removed even if another program has filled it. If removing fails too, that has been used up, so free some space elsewhere first. The Space goes on without being mounted again.

### `lack something that programs have written` (exit `74`)

A program wrote to a file in a Space, and Kleya could not take the data. The system had already told the program that the write was fine, so the program may not know. `kleya space ws flush`, `ws release`, `unmount` and `quarantine restore` name the files with the reason, and fail once for them. The next run succeeds, although the files still lack the data.

| Reason | What to do |
|---|---|
| `no room on the disk` | [Free some space](#no-space-left-on-device-inside-a-space) |
| `read-only here` | This host may not change the file. See the state of its workspace in `kleya space status` |
| `larger than a file can be` | A file in a Space can have at most 16 GiB |
| `its content could not be read or stored` | The bucket did not answer in time, or the local store has failed. See `kleya space status` |

Look at each file, and write it again: save it once more, or repeat the build or download. Then repeat the command. If you do not need the file, delete it. `kleya space status` lists it as one that `may lack` something until it is deleted, replaced or emptied, or the Space is unmounted. On a Node that Kleya has launched, `journalctl -u kleya-spaced@<SPACE>` has a line for each file, also after the Space has ended. On your own machine there is no such log.

A flush or release of one workspace does not fail for a file of another. It names that file on stderr.

If the message says that `the system reports a write that was refused and that kleya-spaced has not seen`, no file is known. Compare the files that were written last with what you expect.

### Every write to a Space fails with `Input/output error`

The disk with the Space's local store has reported an error while Kleya synced it. From then on Kleya cannot know what is on the disk, so it takes no more changes and calls nothing stored. Files stay readable, but edits that are not in the bucket yet are not uploaded either. `kleya space status` shows the workspaces as `failing`, and like the log of `kleya-spaced` says `the local store could not be synced`, with the reason.

Check the disk first. Then unmount the Space with `kleya space unmount work --offline`, and mount it again. Everything that was synced before the error is there. Compare the files that you changed last.

### `the mountpoint is busy`

`kleya space unmount` exits `74` and changes nothing while a program has a file open below the mountpoint or works in it. Find it, end it and repeat the command:

```bash
lsof +D ~/space/work      # macOS and Linux
fuser -vm ~/space/work    # Linux
```

`--force` unmounts anyway. What the system has not written back by then is lost. Everything else is stored or [kept on this host](spaces.md#what-stays-on-a-host).

### `kleya-spaced for '...' cannot start` or `did not start within 5s`

The first message ends with the reason that `kleya-spaced` itself has given, for example a file that it may not open. Correct that and repeat the command.

The second one says `kleya-spaced is already running` if another `kleya-spaced` still has the Space but does not answer. Usually it is about to end after an unmount, and `kleya` has waited for it for five seconds. Repeat the command. If the message stays, look for the process with `pgrep -fl kleya-spaced`.

If the unmount itself is still storing edits, `kleya` waits for up to 30 seconds and then says `the unmount of space '...' that is under way did not end within 30s`. Repeat the command once the unmount has ended.

### `name each workspace that the node may change with --ws`

`kleya space attach --node` exits `2` without `--ws` and `--shared-write`. Name each workspace, for example `--ws agent-1 --ws agent-2`, or give the Node [full access](spaces.md#what-a-node-may-change) with `--shared-write`. The message names the workspaces that the Node says it holds. Check that list before you use it.

### A workspace on a Node is read-only after an attach

The last `kleya space attach` did not name it. Repeat the command with a `--ws` for each workspace that the Node is to change. Nothing is lost: the Node has stored the edits or [kept them](spaces.md#what-a-node-may-change).

### `the directory ... is not empty, and a mount would hide what is in it`

Something has written to the directory while the Space was not mounted there, for example an agent that went on after its grant had expired. Look at the files, move what you need elsewhere, and repeat the command.

### A Space is no longer mounted

Its grant has probably expired, or `kleya-spaced` or the host was restarted. `kleya space status` then shows `mounted=false` and `store=retained`. Run `kleya space mount <NAME>` with the same `--mountpoint`. For a Space on a Node, which is mounted at the same place again, run `kleya space attach <NAME> --node <HANDLE>` with a `--ws` for each workspace that the Node had, or with `--shared-write` if it had that. Edits that were not flushed come back. See [When the grant expires](spaces.md#when-the-grant-expires).

[`kleya status`](cli-reference.md#kleya-status) shows for all your hosts when access ends, before it does.

A program that had a file of the Space open may get `Stale file handle`, or hang when it next uses the file. End it with `kill -9`.

### `nothing complete from its bucket since ...`

`kleya status` says this about a Space that has not heard from its bucket for five minutes or longer. Until that is over, edits stay on this host, and nothing arrives from other hosts. `kleya space status` can show `state=clean` meanwhile, because there is nothing to store.

- **On your own machine**, the usual cause is a login that has expired. The line then says `the AWS login has expired` and names the command that renews it, for example `aws sso login --sso-session corp`. `kleya-spaced` tries again by itself within a minute. `the file with the AWS login is damaged` has a [section of its own](#the-file-with-the-aws-login-is-damaged). `there are no AWS credentials` means that nobody has logged in, or that `kleya-spaced` was started without the `AWS_PROFILE` that you use. `the clock of this host is wrong` means that its time is too far from that of the bucket. Set the clock; no login helps. `check the credential_process of the AWS profile ...` means that the program in this profile gave no login. What it said follows. `kleya-spaced` runs it with only [some of your variables](configuration.md#what-the-daemons-get), and without the programs that a project has installed. If it is `not found`, write its whole path into the profile. If it needs another one, have it read the value from a file of yours, or name a script as `credential_process` that sets the variable and then runs the program. After a change, wait a minute.
- **Otherwise** check the network, and whether the bucket and its access keys still exist.
- **On a Node**, its network may be gone, or its credentials have expired. Run `kleya space attach <NAME> --node <HANDLE>` again, with the `--ws` or `--shared-write` that it had.
- **If the error is not about the network or the login**, the bucket may be reached all the same. A host whose access is limited to workspaces is also named here if it cannot apply what another host has contributed. The error says why, for example a lock file that Git has left, or `large objects are still being fetched`, which ends by itself.

If the line begins with `unknown` and says that no reason is known, the machine has probably just woken up. Run `kleya status` again after a minute.

### `the file with the AWS login is damaged`

The AWS CLI keeps your login in a file: in `~/.aws/sso/cache` after `aws sso login`, and in `~/.aws/login/cache` after `aws login`. All programs that use AWS share it and write it anew, about once an hour or every 10 minutes. If two of them do that at the same moment, the file can end up damaged, and then the AWS CLI and other programs cannot read it.

Kleya's own programs take turns. If another program has damaged the file and your login is still in it, they repair the file, and say so in one line: `repaired the file with the AWS login, which other programs had damaged`. You need to do nothing.

You see the error if too little is left in the file. Run the command that it names, for example `aws sso login --sso-session corp` or `aws login --profile dev`, which writes a new file. If the message names a file outside `~/.aws`, set `AWS_LOGIN_CACHE_DIRECTORY` to its directory for this command. `kleya-spaced` then goes on by itself within a minute. Repeat any other command.

The empty file `kleya.lock` in the same directory is how Kleya's programs take turns. Leave it there.

### `commits of '...' are missing here and in the shared data`

`kleya space status` says this with `state=incomplete`, and `kleya status` says `it cannot show all shared branches`. A branch or tag is there, but some of its commits are not in the bucket. This host shows the other branches, and none that lacks commits. New operations of `jj` from other hosts wait until the commits are there, but for a name in `refs/jj/keep/` only if `jj` needs its commit. Your files are not affected.

A host with access to the whole Space that still has these commits publishes them by itself:

1. Update `kleya` on that host, usually your own machine, and unmount the Space and mount it again there. `kleya space status` shows `unpublished=repo/` and `pending` or `publishing` until it is done.
2. Wait a minute. The other hosts then show the branches by themselves.

Versions up to `v0.1.0-rc.9` could cause this. When the list of shared files became large, they could list a Git pack in a way that hosts which joined later did not find it, and the host that had it said `clean`. If you cannot update that host now, update this one: it finds such a pack by itself.

If it stays after ten minutes, no mounted host has the commits. Mount the Space on each host that has worked in it. If this host took over a workspace while they were missing, release that workspace and attach it again once the other host has published them.

A host without a mount cannot tell whether commits are missing, so it never says this.

### Commits of another host do not appear

Look at the `shared` line of `kleya space status <SPACE>` on both hosts.

- **On the host with the commits**, `state=pending` means that they are not stored yet, and `failing` that they could not be. `last_error` says why. If the host is limited to workspaces and holds none, attach one: its commits are stored with it. `local_only=jj: …` means that `jj` is missing where `kleya-spaced` runs or older than 0.39.0, so other hosts do not see its bookmarks, and `local_only=repository: …` that the repository has a format that cannot be shared. `local_only=artifacts/<file>` means that the file was written directly to its path: rename it, for example with `mv`, to publish it.
- **On the other host**, `state=incomplete` means that commits [are missing in the bucket](#commits-of--are-missing-here-and-in-the-shared-data). `last_error` names a contribution that could not be shown, for example because an object is damaged or Git holds a lock on the ref. It is tried again by itself, at the latest after ten minutes. `large objects are still being fetched` is no failure: files larger than 10 MiB arrive after the other commits.

- **If the branch did not move although the commits are there**, it is checked out on that host. Its new value is at `space-shared/<branch>`. A branch that both hosts had changed is at `space-diverged/<branch>-<host>`. See [Branches that all hosts share](spaces.md#branches-that-all-hosts-share).

### `the shared '...' is not applied, because a Git command has locked it`

Git locks a branch or tag while it changes it, and Kleya waits for that. New operations of `jj` from other hosts wait too, because `jj` would otherwise delete or move back the bookmark. The next look, after 30 seconds at the latest, applies both, and the message goes.

If it stays, a Git command was killed and has left its lock. Make sure that no `git` or `jj` command is running in the Space on this host, and delete the files that the message names, for example:

```bash
rm -f ~/space/work/repo/.git/refs/heads/main.lock ~/space/work/repo/.git/packed-refs.lock
```

### `jj cannot use the operations of other hosts here, so they wait`

Commits that `jj` has marked on another host are missing here, and `jj` could not load the new operations in a copy without them. Your own work with `jj` goes on. Kleya looks for all shared files again by itself, so the message normally goes at the next look, after 30 seconds at the latest. If it stays, no mounted host may have the commits: do what [`commits of '...' are missing here`](#commits-of--are-missing-here-and-in-the-shared-data) says.

### `snapshot CBOR exceeds limit`

If `last_error` says `snapshot CBOR exceeds limit`, the repository has too many loose objects for one snapshot. Run `git gc` in the Space on the host with the commits.

### `Cannot find module` or `TS2307` in a Space

pnpm and uv keep packages [outside the mount](spaces.md#packages-and-build-files-outside-the-mount) in `kleya space exec`, and the workspace has links to them.

- **After an unmount, a crash or `scratch clean --host-files`** the packages are gone and the links are left. Run `uv sync`. For pnpm delete `node_modules/` and run `pnpm install`: 11.23 to 11.27 and 12.0 to 12.6 otherwise answer `Already up to date` and repair nothing.
- **A program from `pnpm add -g`** that was installed in `kleya space exec` has lost its packages at the unmount. Install it again outside, or with `--no-host-files`.
- **A package imports what it does not declare.** Add the dependency with `packageExtensions` in `pnpm-workspace.yaml`.
- **A bundler, a development server or a container** does not follow the links, or may not read files outside the project. Allow it the directory in `KLEYA_HOST_DIR`, or set `virtualStoreType: project` in `pnpm-workspace.yaml`.

### `ERR_PNPM_ABORTED_REMOVE_MODULES_DIR_NO_TTY`

`node_modules/` was installed into the mount before, and pnpm wants to replace it. Without a terminal it cannot ask. Delete `node_modules/` and repeat the command, or keep it with `--no-host-files`.

### ``Failed to parse: `.../config/uv/uv.toml` ``

The `uv` that runs is older than 0.11.22 and does not know a setting that Kleya has written. `kleya space exec` looks at each `uv` in `PATH`, but not at one that the project has installed or that a version manager chooses. Update it, set `UV_NO_CONFIG=1` for the command, or start it with `--no-host-files`.

### `.venv`: `File exists (os error 17)`

`uv` was started outside `kleya space exec`, and `.venv` is a link to an environment that is gone. Run `uv sync` in `kleya space exec`, or delete `.venv`.

### Cargo hangs, or build files are missing in `target/`

In `kleya space exec`, Cargo from 1.91 on keeps its intermediate files [outside the mount](spaces.md#packages-and-build-files-outside-the-mount). `target/` has only the finished programs.

- **A build that stops at `Compiling` and never ends.** A build script starts Cargo for its own workspace. Both now use one build directory, and each waits for the other. `cargo build -vv` then says `Blocking waiting for file lock on build directory`. Stop the build, and remove `CARGO_BUILD_BUILD_DIR` from the environment of the inner Cargo, for example with `Command::env_remove`. To go on without a change, run the build with `env -u CARGO_BUILD_BUILD_DIR`. `kleya space exec` recognizes most such scripts and [leaves Cargo alone](#pnpm-uv-or-cargo-keeps-its-files-in-the-mount), but not one that was written after the shell was opened, or one that starts Cargo through `make` or a crate that Kleya does not know. On Linux it notices such a build within about 20 seconds and says `a build waits for ever`, except in a session on a Node and with `--no-watch`.
- **A script or test finds nothing in `target/debug/deps` or `target/debug/build`,** or no program beside its own. Use `CARGO_BIN_EXE_<name>` in tests, and the paths that `cargo build --message-format json` prints in scripts.
- **A program in `target/` is new after each `cargo build`,** also if nothing was compiled, because it is copied from the other disk. `make` then repeats what depends on it.
- **`No such file or directory` during a build** follows an unmount or `scratch clean --host-files` that has deleted the files. Build again.

To have everything in `target/` again, set `target-dir = "target"` under `[build]` in `.cargo/config.toml`, or use `--no-host-files`.

### `pnpm`, `uv` or `cargo keeps its files in the mount`

`kleya space exec` could not find out whether you or the project have chosen a place for packages or build files, and so changed nothing for this tool. The rest of the line has the reason: a settings file that cannot be read, a `uv` that is too old, or a `uv` in `PATH` that another host or the project can have put there, such as one in an activated `.venv` of the Space.

**`'build.rs' seems to start another Cargo`,** or `'Cargo.toml' uses 'escargot' in a build script`: Such a build could wait for ever, so Cargo builds in the mount as before, only slower. If the script removes `CARGO_BUILD_BUILD_DIR` from the environment of the Cargo that it starts, for example with `Command::env_remove`, both work outside the mount.

## Exit code `75` (`LeaseFenced`) recovery

**Exit code `75` means that another machine has taken over your workspace, or that this one could not reach the bucket for too long.** This host may not write to the workspace any more. Your edits are kept. `kleya space status <SPACE>` says why:

- **`paused`:** The workspace is in `strict` mode and could not check its lease in S3 for **120 seconds**. It is read-only, and your edits stay on this host. Restore the connection to S3. The workspace is writable again within about 20 seconds, without a new attach, unless another host has taken it. Then start the program again that `kleya space exec` has stopped. If this happens often, attach the workspace with `--lease-mode optimistic`.
- **`fenced`:** Another host has taken over the workspace (`--takeover`). Follow the steps below.
- **`failing` with `last_error`:** Another host has taken the workspace, and your edits could not be moved to quarantine yet. They are kept, and `kleya-spaced` tries again every 20 seconds.

After a takeover, `kleya-spaced` switches the workspace read-only, stores your version of it in the bucket, and then moves it into the read-only quarantine tree so no work is lost. Without unstored edits there may be no quarantine:

```text
<mountpoint>/ws/.quarantine/<ws>@epoch-<N>/
```

### Recovery steps

1. **Look at the status and the quarantines:**
   ```bash
   kleya space status <SPACE>
   kleya space quarantine list <SPACE>
   ```
2. **Attach a new workspace, or take the old one back:**
   ```bash
   # Attach a new workspace to continue working without disturbing the current holder:
   kleya space ws attach <SPACE> <NEW-WS>

   # Or, if you are certain the other host is gone, take over the original workspace:
   kleya space ws attach <SPACE> <WS> --takeover
   ```
3. **Bring your edits back:** Add `--ws <NEW-WS>` if you attached a new workspace. Newer work of the other host stays, and your version of such a file is put beside it as `<file>.conflict-<host>`.
   ```bash
   kleya space quarantine restore <SPACE> <WS>@epoch-<N> --dry-run
   kleya space quarantine restore <SPACE> <WS>@epoch-<N>
   ```
   You can also compare the trees with `diff -ru` and copy single files out of `ws/.quarantine/<WS>@epoch-<N>/`.
4. **Verify commits and clean up:** Commit your recovered changes in the active workspace (`jj status` / `git status`). Then delete the quarantine:
   ```bash
   kleya space quarantine delete <SPACE> <WS>@epoch-<N>
   ```
   Commits that this host has not stored yet go out with the next workspace that it attaches, so attach one and wait for `state=clean` in the `shared` line of `kleya space status <SPACE>`. See [Getting edits back from a quarantine](spaces.md#getting-edits-back-from-a-quarantine) for what happens to each file, to commits, and to quarantines of a host that is gone.

If `restore` exits `74`, its message says what is missing: the restored files are not in the bucket yet, so keep the quarantine until `kleya space ws flush` succeeds; or its commits and artifacts are not all shown, so repeat the command once the named problem is solved; or the content of a file is gone from the bucket. In that case, look for it in `ws/.quarantine/` on the host that made the edits before you delete anything.

### `The target repo already exists`, or `not a git repository`

`git status` in a workspace says `not a git repository`, or `jj git init` in `repo/` says `The target repo already exists`. The workspace is still empty: a checkout is missing. This makes one, from the branch `main`:

```bash
kleya space ws attach <SPACE> <WS> --from main
```

Do not run `jj git init` in `repo/`, or in an empty workspace. In a new Space there is no `main` yet, so [make the first commit](spaces.md#begin-with-jj).

- **`no revision '...'`:** the Space has no such branch, tag or commit. `git -C ~/space/<SPACE>/repo branch -a` lists the branches.
- **`could not be read within 60 seconds`:** this host cannot reach the bucket, or is still reading. Look at `last_error` in the `shared` line of `kleya space status <SPACE>`, and repeat the command.
- **`is attached and has files`:** `--from` never writes over files. Move them away first, including those whose names begin with a dot.
- **`has files that the checkout did not make`:** the checkout has failed and is removed, and somebody has written files into the workspace meanwhile. They are still there. Move them away before you repeat the command.
- **`is not jj 0.48.0 or newer`, or `jj is not installed`:** install a newer `jj`, or use the Git command in the message.
- **`unknown repository extension found: relativeworktrees`:** your `git` is older than 2.48. Install a newer one. On a Mac, `brew install git` does that.
- **`is a missing but already registered worktree`:** somebody has deleted the files of the workspace together with its `.git`. Run `git -C ~/space/<SPACE>/repo worktree prune`, and repeat the command.

### A workspace `has a repository of its own`

Somebody has run `git init`, `git clone` or `jj git init` in an empty workspace. The commits there are not in the repository of the Space, so no other host shows them. If that is what you want, ignore the line in `kleya space status`.

To bring the commits into the Space, give your work a bookmark, fetch it, move the old files away, and check it out again. For the workspace `agent-1` of the Space `work`:

```bash
cd ~/space/work/ws/agent-1
jj bookmark create rescued -r @
cd ~/space/work/repo
git fetch ../ws/agent-1 rescued:rescued
mkdir ~/agent-1-old
find ../ws/agent-1 -mindepth 1 -maxdepth 1 -exec mv {} ~/agent-1-old/ ';'
kleya space ws attach work agent-1 --from rescued
```

- **Without `jj`**, commit everything, and run `git branch rescued` in place of the line with `jj`.
- **If `git fetch` says that `../ws/agent-1` does not appear to be a git repository**, the repository of `jj` is not colocated. Run `jj git export` in the workspace, and then `git fetch ../ws/agent-1/.jj/repo/store/git rescued:rescued` in `repo/`.
- **Other branches** come over in the same way, each with its name in place of `rescued`.
- Delete `~/agent-1-old` once you have everything. It also has the files that Git ignores.

### `.../git is not used`, or `git is not installed`

`kleya-spaced` runs `git` and `jj` by itself, for as long as the Space is mounted. So it passes over a program that somebody else could have put there. If none is left, work with commits does not reach other hosts, and `last_error` in the `shared` line of `kleya space status <SPACE>` says why:

- **`it is in the project <directory>`:** you have mounted the Space from `npm run`, or with `direnv`, and the `PATH` had a directory of that project. Everybody who can push to the project could replace the program. Install `git` for your user or for the machine, for example with your package manager. If the directory is your own collection of tools, a link to the program is enough, in a directory of your `PATH` such as `~/.local/bin`. Then unmount the Space and mount it again.
- **`other users can change it or a directory it is in`:** if you trust the program, take the right away, for example with `chmod go-w ~/.local/bin ~/.local/bin/git`. If it belongs to another user, install your own. Then unmount the Space and mount it again. A directory that Homebrew has made on a Mac is fine as it is, also for the other users of the Mac.
- **`<directory> of the PATH did not answer`:** the directory is on a disk or a server that was too slow, or away, when the Space was mounted. Unmount the Space and mount it again once you can list the directory.
- **`git is not installed`:** there is none in the `PATH` with which the Space was mounted.

A `git` from your system, Homebrew, mise or nix, or in `~/.local/bin`, is used as before. A directory counts as part of a project if it is below `node_modules`, or if it or a directory above it has `.git`, `.jj`, `.hg`, `.envrc` or `package.json`. Your home directory itself, and a hidden directory right in it, such as `~/.asdf`, do not count as one if they have such a file.

### `jj may hide commits`, or files disappeared after a `jj` command

`kleya-spaced` sets `git.abandon-unreachable-commits = false` in each `jj` repository of a Space. Without that, `jj` prints `Abandoned <n> commits that are no longer reachable` when a branch is gone, and removes the files of these commits. If `last_error` in the `shared` line of `kleya space status <SPACE>` says `jj may hide commits in ws/<ws>`, the setting is missing there. The reason follows:

- **`Permission denied` or `Read-only file system`:** `kleya-spaced` cannot write to `~/.config/jj/`, or to `$XDG_CONFIG_HOME/jj/`. Correct the permissions.
- **`jj is not installed`:** `kleya-spaced` looks on its own `PATH`, but not in the Space itself, and in `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin` and `/usr/local/bin`. Install `jj` in one of them. If nobody uses `jj` on this host, you can ignore the line.
- **`<path>/jj is not used`:** other users can change the program, or it is in a project. [The same rules](#git-is-not-used-or-git-is-not-installed) hold as for `git`.
- **`Configuration cannot be parsed`:** correct the file that the message names.
- **`jj has not answered within 5 seconds`:** the host is busy, or your home directory is slow. If the line stays, run `jj config list --repo` in the workspace to see what `jj` waits for.

If `local_only` has `the settings in <path> cannot be moved to your configuration directory yet`, the cause is the same. These are settings of a `jj` before 0.37, and they stay where they are until `~/.config/jj/` can be written.

It is tried again within a minute. If files disappear although `last_error` names nothing, your shell may have another `XDG_CONFIG_HOME` than `kleya-spaced`, and then `jj` reads other settings. In both cases, run this in the workspace yourself:

```bash
jj config set --repo git.abandon-unreachable-commits false
```

**To get hidden commits back**, for example those that an earlier version of Kleya has not protected, set the value as above, and then look for the operation `import git refs` that hid them:

```bash
jj op log                               # find the ID of the operation
jj op show <operation>                  # lists the commits as (hidden)
jj bookmark create rescued -r <commit>  # the last one that you need: those before it come along
jj rebase -s @ -d rescued               # put your current work on top of it
```

`jj op restore` brings them back too, but it also takes everything out of the workspace that you have done since.

### Files `._<name>` are in a commit

On a Mac, an earlier version of Kleya let `jj` add the files in which macOS keeps [extended attributes](spaces.md#extended-attributes-on-macos), such as `._README.md`. Git left them out. The present version leaves them out with `jj` too, but `jj` goes on with a file that a commit has already, and Kleya changes no commit of yours. To take them out, mount the Space with the present version, and run this in the workspace:

```bash
cd ~/space/work/ws/agent-1
jj file untrack 'glob:**/._*'
jj split -m "chore: remove attribute files of macOS" 'glob:**/._*'
```

The new commit has nothing else, and your other changes stay in the working copy. If there are none, `jj` warns that `All changes have been selected`, which is fine. Then move your bookmark to the new commit, for example with `jj bookmark set main -r @-`. Do this in each branch that has such files, or merge the commit into it.

The files stay on your Mac, with the attributes. Earlier commits still have them, and if you go to such a commit and back, `jj` deletes the files with the attributes.

If `jj` says that a file is `not ignored`, the Space is still mounted by the earlier version, the file is one that a `.gitignore` brings back, or `repo/.git/info/exclude` is a file of your own without the line `._*`. Add the line there, or to a `.gitignore`.

### `Ref was in a conflicted state from the last import`

Two hosts have changed a branch, and `jj git export` does not write it until you have imported. Nothing is lost. Run `jj git import`, set the bookmark again and export. See [Merging a branch that has diverged](spaces.md#merging-a-branch-that-has-diverged).

## `this host already has a Space` (exit `2`)

`kleya space init` found a configuration (`<name>.json`), a root key (`<name>.key`), an access record (`<name>.access`) or, on macOS, a keychain item of the service `dev.kleya.space.<name>`. It names what it found and has changed nothing. A symbolic link counts too, even if it leads nowhere.

- **You want to use that Space:** run `kleya space mount <name>`.
- **You want other settings:** edit `~/.config/kleya/spaces/<name>.json`.
- **You want a new Space:** choose another name.
- **An earlier `init` did not finish**: repeat the command. See [the next section](#init-did-not-finish-exit-74-or-2).
- **`<name>.json` is missing or cannot be used:** put a good copy of it back to use the Space.
- **The root key is not where `<name>.json` says:** put your copy of the key back. A symbolic link does not count as a key. If an earlier `init` was interrupted before it stored a key, there is none to lose: move `<name>.json` to another directory and repeat `init`.

## `init` did not finish (exit `74` or `2`)

`kleya space init` has created the configuration and the root key, but the Space is not known to be in the bucket. Both files stay. Do not delete or move them: the upload may have arrived, and then only this key opens the Space.

- **`the manifest is not known to be in ...` (exit `74`), or you pressed Ctrl-C (exit `130`):** correct what the message names and run the command at its end, which is the one that you gave. It finishes the Space with the same key, or says that the Space is `complete`; then mount it. You can leave out options, but one that you give must be what `<name>.json` says. Only `--vcs` is not in that file, so give it again.
- **`is not known to be on the disk` (exit `74`):** the disk or `~/.config/kleya/spaces/` cannot be written to. Nothing was uploaded. Correct that and run the command at the end of the message.
- **`another host has made a Space in ...` (exit `2`):** the prefix has objects that your root key does not open. Your key was not used there. Change `prefix` in `<name>.json` as the message says, then run the command at its end. If you are sure that it is your own Space and that you have used it, do not change the file, and check whether the key and `bucket` are the right ones.
- **`has changed its keys since it was made` (exit `2`):** this is a Space that you have used, and it has lost `manifest.sealed`. Its work is still there: run `kleya space mount <name>`.
- **`the root key opens ... and does not open ...` (exit `2`):** the prefix has records of this Space and others. `init` stores nothing there. If it is your Space, mount it; it works without a manifest, with default settings.
- **`cannot tell what is in ...` (exit `74`):** `init` could not list or read the prefix, and has changed nothing. On AWS this needs `s3:ListBucket` and `s3:GetObject` for the prefix.

## The prefix of a new Space is in use or unknown (exit `2` or `74`)

`kleya space init` looks at the prefix before it writes anything, and has changed nothing here or in the bucket.

- **`is in use` (exit `2`):** the prefix holds a Space or parts of one. The message names what it found, for example `manifest.sealed` or `leases/`. For a new Space, run the command that the message ends with; it uses another prefix. To use the Space that is there, you need its `<name>.json` and its root key from the machine on which it was made. Do not empty the prefix unless you are sure that nobody needs that Space. A Space without `manifest.sealed` can still hold work.
- **`cannot tell whether ... is empty` (exit `74`):** the bucket does not exist, cannot be reached, is in another region than `--region` says, or you may not list it. The message has the answer of the store, such as `NoSuchBucket` or `AccessDenied`. On AWS, `init` needs `s3:ListBucket` for the prefix, `s3:PutObject` and `s3:GetObject`. Repeat the command when it is corrected.
- **`this kleya-spaced is older than kleya` (exit `2`):** run `kleya cap update spaces`.

## `there is nothing of the Space`, or `the Space has no manifest`

- **`there is nothing of the Space ... in ...` (exit `2`):** `kleya space mount` or `kleya space attach` found neither a Space in the prefix nor anything of it on the host, and has stored nothing. If the Space holds work, `bucket`, `prefix`, `region` or `endpoint_url` in `~/.config/kleya/spaces/<name>.json` names another place than before: correct it. If you have only just made the Space, its `init` did not finish: run the `kleya space init` that the message ends with. Do not run it for a Space that you have used, because it would make an empty one in the wrong place.
- **`the Space ... has no manifest, so its settings are the default ones`:** the Space works. Only `manifest.sealed` is not in the bucket, which has the `--vcs` of the Space and its ignore patterns. If work is missing too, do not run `init`: `bucket`, `prefix`, `region` or `endpoint_url` in `~/.config/kleya/spaces/<name>.json` may name another place than before. Correct it, and mount again. If nothing is missing, go to the machine with the root key and run the `kleya space init` that the message names, with the `--vcs` that you want. Then run `kleya space mount` or `kleya space attach` again on each host. If the message names no command, the Space has changed its keys and stays without a manifest.

## Refused Space records (exit `2`, or `74` from `gc`)

### `record '<key>' refused` because of its time

Records in the bucket count only if the store received them while their writer's grant was live. A record is refused if its own time and the store's differ by more than five minutes, if it was uploaded in parts, or if it is dated outside its grant.

1. On a machine with the root key, list every failing record. This changes nothing:
   ```bash
   kleya space recover <SPACE>
   ```
2. Use the repair that fits:
   - Many records with `reason=time`, after the bucket was copied or restored: `kleya space recover <SPACE> --copied`. See [Moving a Space to another bucket](spaces.md#moving-a-space-to-another-bucket).
   - A key under `leases/`: `kleya space recover <SPACE> --ws <WS>`. The key does not show the workspace's name. The command prints the name on stderr if the lease can still be read. It is also the workspace that you were attaching or flushing when the host refused the lease.
   - A key under `roots/`: [repair the shared data](spaces.md#repairing-shared-data).
   - Another key: delete the object, once you know what wrote it. For `quarantine/`, rescue the edits first.

### `the stored lease of workspace '<ws>' ...` is missing or older

The bucket has gone back to an earlier lease, or lost it, for example after an old object version was restored. The host that prints this has seen a newer one. It changes nothing in the bucket and keeps your local edits.

Run the command from the message, as printed, on a machine with the root key:

```bash
kleya space recover <SPACE> --ws <WS> --mark <MARK>
```

Then attach the workspace again. `kleya space recover <SPACE>` alone can report no failure there, because that machine may never have seen the newer lease.

## Revoked Space grants and changed keys (exit `2`)

### `this grant was revoked`

The owner of the Space has ended this host's access. The Space is unmounted here. Ask the owner whether you should have access again; they give it with `kleya space mount` or `kleya space attach`.

Edits that were not flushed stay encrypted on this host. After a new grant they go to quarantine, because the workspace has been released meanwhile. See [recovery](#recovery-steps).

### `this host has not received the keys of generation ...`

The keys of the Space were changed and this host was left out, for example because its record in the bucket was damaged or it was attached at the same moment. It can still read what it could read before, and keeps your edits, but cannot store them. On a machine with the root key, attach the Space again, with the options that the host had before (`kleya space members` shows its workspaces):

```bash
kleya space attach <SPACE> --node <NODE> --ws <WS>   # repeat every --ws, or --shared-write, that the Node had
# or, if this is that machine
kleya space mount <SPACE>
```

### A host cannot get the new keys

`kleya space revoke` and `kleya space rotate-keys` change nothing if a host with access could not get the new keys. The message gives the object key, the Node if this machine knows it, and one of these reasons:

- **`unreadable`:** attach the Space on that host again. If no host uses it any more, delete the object.
- **`unknown-key`:** an access record is missing. Wait two minutes and repeat the command: a host that has the record puts it back in that time. If no host and no other machine with the root key has it any more, [replace the lost record](spaces.md#a-lost-access-record). That removes every host from the Space until you attach it again.
- **`no-presence`:** attach the Space on that host again, or unmount it there.
- **`over-limit`:** unmount the Space on hosts that no longer need it.
- **`not-in-record`:** the host attached while the keys were changed. The change is in force. Attach the Space there again.

If the revocation is urgent, repeat the command with `--allow-undelivered` and attach the Space on those hosts again afterwards.

### Access records in conflict

Two machines with the root key have changed the access record without knowing of each other. This happens only if an older record was put back into the bucket, or a newer one was withheld from one of them. Each record may lack a revocation that the other has, so a host that only one of them revokes may have had access until now.

On a machine with the root key, run:

```bash
kleya space rotate-keys <SPACE>
```

The new record has the revocations of all the others. A host that the message names, and that should have access, must be attached again. Then run `kleya space members <SPACE>` and check that only the right hosts are listed.

### `the store holds an older record than the one the grant was made from`

The bucket showed the host an older access record than the one that your machine knows. Somebody with access to the bucket may have put the older one back. Run the `kleya space mount` or `kleya space attach` command again: it first stores the newest record that your machine has. If this happens repeatedly, check who can write to the bucket. See [Removing a member](spaces.md#removing-a-member).

### `<name>.access` or `access.signed` cannot be used

A saved access record is damaged, too large or of another Space. The message names the file.

- **`<name>.access`**, on a machine with the root key: do not delete it at once. Follow [A damaged local copy](spaces.md#a-damaged-local-copy).
- **`access.signed`**, in the state directory of a host's `kleya-spaced`: delete it and attach the Space on that host again. The host then accepts the record in the bucket.

### `the saved format record '...' cannot be used`

`format.signed` in the state directory of `kleya-spaced` is damaged, or of an earlier Space with the same name. It says up to which [format](spaces.md#update-the-hosts-of-a-space) the Space is used. Delete the file that the message names, and repeat the command: this host then goes by the record in the bucket. If you are not sure that the Kleya on this host is the newest one that uses the Space, update it first.

### `no last good lease is known`

A revoked host has replaced the lease of a workspace after it was revoked, and the access record does not say which lease was the last good one.

- If another host has used the workspace, run `kleya space recover <SPACE>` there or read its error message, and run the command from the message with the `--mark` that it prints.
- If the revoked host had created the workspace, delete the object that the message names. The name is then free, and nothing that others stored is lost.

### `412 Precondition Failed without epoch advance`

`kleya space recover --ws` has replaced the lease of this host without counting it, either because that lease had reached the bucket more than five minutes late, or because the command was given an older `--mark` than the one that this host prints. This host cannot store its edits, but keeps them.

1. On another host, run `kleya space ws attach <SPACE> <WS> --takeover`.
2. Wait until this host has moved its edits to quarantine, then take the workspace back here with the same command and follow the [recovery steps](#recovery-steps).

If you have no other host, attach a new workspace on this one and copy your files into it.

## Incomplete or uncertain Space data (exit `74`)

### `garbage collection stopped`

`kleya space gc` could not tell what is still in use, so it deleted nothing further. The message names the object and how many objects had been deleted before; those were not in use.

1. If the object is a record or a snapshot, list what fails with `kleya space recover <SPACE>` and repair it as described [above](#refused-space-records-exit-2-or-74-from-gc) or [below](#a-workspace-has-lost-files-incomplete).
2. If the store could not be reached or the lock was lost, wait a minute.
3. Run `kleya space gc <SPACE>` again.

### A workspace has lost files (`incomplete`)

Objects are gone from the bucket, for example because of a lifecycle rule or a manual deletion.

1. Find the damage. This changes nothing:
   ```bash
   kleya space recover <SPACE>
   ```
2. On every host that has the workspace mounted, copy out what can still be read, then unmount it there.
3. Restore a complete snapshot. The command shows it, lists the lost files and asks:
   ```bash
   kleya space recover <SPACE> --ws <WS>
   ```
4. Add `--accept-loss` only if no complete snapshot is left, or if the newer changes matter more to you than the lost files.
5. Attach the workspace again and copy the rescued files back.

For a key under `roots/`, the shared branches, artifacts or files are affected. [Repair the shared data](spaces.md#repairing-shared-data) instead.

A `quarantine/` record whose snapshot is gone cannot be repaired. `kleya space quarantine list <SPACE>` shows it as `incomplete`. Copy what the host that made the edits still has in `ws/.quarantine/`, and delete it with `kleya space quarantine delete`.

### `flush of workspace '<ws>' is incomplete`

Your edits are not yet safely in the bucket. They are kept on this host. In a mounted Space, `kleya-spaced` tries again by itself, at least once a minute, and `kleya space status` shows whether it has succeeded. If the command was an unmount, the Space may no longer be mounted but still holds them. If the message is about branches, commits and artifacts, it is still mounted. See [Commits of another host do not appear](#commits-of-another-host-do-not-appear).

- If the message names a path, its content can no longer be read from this host, a peer or the bucket. Delete the file or put it back from another copy, then retry. After a failed unmount, run `kleya space mount` first to reach the file.
- Otherwise the upload took longer than six hours, or an uploaded object could not be found again. Retry.

`kleya space unmount --force` ends the daemon although the edits are not stored. They [stay on this host](spaces.md#what-stays-on-a-host) until you mount the Space again. Only `--discard` deletes them.

### `the kleya-spaced that serves space '...' is older than this kleya`

`kleya update` replaced `kleya` while the Space was mounted, and the mount keeps the `kleya-spaced` that it was started with. `kleya space exec` needs both of the same release. End the programs that use the mount, run `kleya space unmount <NAME>`, and mount the Space again with the same `--mountpoint`.

### `kleya-spaced of space '...' is of build ...` (exit `74`)

`kleya` and the `kleya-spaced` of the Space are of different versions, and one of them does not know what the other has sent. Most often you have run `kleya update` while the Space was mounted: the mount goes on with the program that it was started with. Most commands work all the same, and only this one does not. Your edits are safe.

- **On your machine,** end the programs that use the mount, run `kleya space unmount <NAME>`, and mount the Space again with the options that you used before.
- **For a Node,** run the three commands of the message on your machine. They send the new program to the Node, unmount the Space there and attach it again. The new attach replaces the last grant, so repeat each `--ws`, or `--shared-write`. The program has to be built for the Node. If your machine is a Mac and the Node runs Linux, the first command makes [the Node download it](getting-started.md#6-update-kleya) instead. Use that one as well if the two have different processors.
- **If the message says that what was asked may have been done,** look before you repeat the command, for example with `kleya space status <NAME>`.
- **If it still fails after a new mount,** your `kleya` is the older one. Run `kleya update`.

### `this host is outdated: the Space is used with a newer Kleya`

Another host stores shared data that the `kleya-spaced` of this host does not know. This one could damage it, so it neither stores nor takes shared branches, artifacts and `shared/` any more. Your edits and commits are kept, and [your workspaces go on](spaces.md#update-the-hosts-of-a-space).

- **On your machine,** run `kleya update`, then the `kleya space unmount` of the message, and mount the Space again. If the message has `--offline`, shared changes wait on this host: a plain `unmount` fails until they are stored, and `--offline` keeps them here for the next mount. Never use `--discard` instead.
- **For a Node,** run the commands of the message on your machine. They are those of [the entry above](#kleya-spaced-of-space--is-of-build--exit-74). A message that you read on the Node itself says so too, because only the machine of the owner can attach the Space again.
- `kleya space ws attach` of a workspace that another host stored and `kleya space quarantine restore` end with this message and exit `2`. They work after the update.

### `is older than what the Space is used with ... It got no access` (exit `2`)

The Space has a newer format, and the `kleya-spaced` that you wanted to give access is of `v0.1.0-rc.9` or older. It would not notice that it is outdated, and could damage shared branches. Run the commands of the message, which update it. If the access of that host has ended while edits were waiting there, it refuses the `unmount`. Repeat it with `--offline`, which keeps the edits for the next mount. Never use `--discard` instead. Nothing was changed.

### `is newer than this kleya and stores data of format ...` (exit `2`)

The `kleya-spaced` that you wanted to give access is newer than the `kleya` with the root key. Run `kleya update` on this machine, then repeat the command. The machine with the root key always comes first.

### `this kleya is outdated: Space '...' is used with a newer one`

`kleya space gc`, `revoke`, `rotate-keys` and a `recover` with a repair exit `2` and change nothing, because this `kleya` cannot tell what newer data refers to. `kleya space members` and a `recover` without a repair go on, and print this as a note: what they cannot read may be newer and not damaged. Run `kleya update` and repeat the command. Delete nothing before that.

### `the local store at '...' cannot be used`

The encrypted local store of the Space on this host is damaged, was made by another version of Kleya, or belongs to another Space of the same name. It may have edits that are stored nowhere else, so Kleya leaves it alone and does not mount the Space.

- To keep the edits for later, for example until you have the matching version or the earlier Space's configuration again, move the directory named in the message away and mount the Space again. They can be read only with the keys of the Space they belong to.
- If you do not need them, run `kleya space unmount <NAME> --discard` and mount the Space again.

### `the local store of space '...' is not where the configuration says`

[`store_dir`](spaces.md#put-the-local-store-on-another-disk) was added, changed or removed, or this command has read another configuration file. The store exists at another place, and Kleya does not begin a second one. Nothing was mounted or changed. The message has both places and the file. If the Space was mounted already, the message says that it stays mounted, and only its grant is renewed.

- To go on with the store where it is, set `store_dir` to the directory that the last line of the message names.
- To move it to the place that the configuration names, run the command that the message shows, `kleya space store move <NAME>`. If the Space is mounted, unmount it first with `kleya space unmount <NAME> --offline`. Every edit [moves with the store](spaces.md#put-the-local-store-on-another-disk).

### `the local store of space '...' is at '...', which is not there`

The disk with the local store is not connected, not mounted or has another path. The store may have edits that are stored nowhere else, so Kleya creates no new one.

- Connect the disk and repeat the command.
- If the disk has another path now, set [`store_dir`](spaces.md#put-the-local-store-on-another-disk) to the directory on it that has the directory of the Space.
- If the disk is lost, `kleya space unmount <NAME> --discard` gives the store up. If `store_dir` still names that disk, change it before you mount again.

If the message says that the Space `is about to go on with the local store of an earlier version`, a mount was interrupted while Kleya began to use that store. Connect its disk and repeat the command.

If the message says `not there as it was made`, something else is at that path, or its owner or mode was changed. It gives the reason.

### `an earlier version of Kleya has kept data of space '...'`

Earlier versions kept the local store below `XDG_STATE_HOME` if that variable was set. Kleya no longer does. Add the line that the message shows to your configuration and repeat the command. Kleya goes on with that store and copies nothing.

If the message says that the directory in `XDG_STATE_HOME` does not exist, connect its disk. If you never kept a Space there, run the command that the message shows, which goes on without the variable.

### A Space has two local stores

An earlier version of Kleya made a second store, or somebody has copied one. Both may have edits, so Kleya uses neither until only one is left. Follow the steps in the message. They set one store aside, bring the other into the bucket, and go on with the first, some of them with `kleya space store move`. Do not delete either.

### A directory cannot be used for the local store

- **It does not exist.** Kleya does not create the directory that `store_dir` names. Check the path and the disk, and create it.
- **Its file system is not suitable.** Use APFS on macOS, and ext4 or XFS on Linux.
- **It is not empty.** `<store_dir>/<NAME>/` has files that are not of this Space. Name another directory.
- **It is in the place of a local store.** The directory belongs to the store of another Space, which would delete yours with its own. Name one beside it.
- **It is among the host files of a Space.** Everything in `~/.cache/kleya/workspaces/<ID>/` is deleted when that Space is unmounted. Name another directory.
- **It has a marker that this host does not know.** Another computer uses the disk for a Space of the same name, or this host has given the store up. Only if you are sure that no other computer uses it, delete `place.json` there and repeat the command.

### `missing field 'key_id'` when attaching a Space

The Space was created by an earlier release, whose records this release cannot read. The message can also name `store_copies`. Replace it with a new Space:

1. With the **earlier** release, mount the Space, copy your files out of the mount, push your commits, and unmount.
2. Update `kleya` and `kleya-spaced`.
3. Run `kleya space init` with a **new name**, and a new prefix or an empty bucket. `init` refuses the old name while this machine has the old Space's files, and a prefix that already holds a Space.
4. Mount the new Space and copy your work in.

## Exit code `76` (`RevokeNotAcknowledged`)

`kleya node revoke` has revoked the Node on this host and closed its sessions, but the Node did not acknowledge. The reason is on stderr. Your host no longer trusts the Node, so nothing is left to do for its safety. To let the Node know, repeat `kleya node revoke <HANDLE>` when it is reachable. A Node that acted on the notice but whose answer was lost stays silent, and the command keeps exiting `76`.

The Node's access to your Spaces is separate, and `76` says nothing about it. Read stderr, or `spaces` in the output of `--json`: every Space in which it may still have access is named with the command that ends it.

## Exit code `77` (`MemoryExhausted`)

The kernel of the Node ended a process of your session because memory ran out, and the program then failed. The line on stderr names the limit:

- **`which reached its limit of …`:** this session used up what [one session may use](nodes.md#memory). Run fewer jobs at once, for example `cargo build -j 4`, launch a larger Node, or give the session more with `--memory`.
- **`all programs on the Node together reached …`:** several sessions were large at the same time. Run them one after the other, give each a smaller limit with `--memory`, or use Nodes of their own.
- **`the machine had no memory left`:** something outside of the sessions used it.

A Node that has [no limits yet](nodes.md#nodes-that-you-set-up-or-launched-earlier) cannot tell why a program was ended. You see only its status, often `137`, and no such line. A program can also end with `77` itself: then there is no such line either.

If a session loses processes although its programs are small, look for large files in `/tmp`, which are memory on Amazon Linux 2023: `du -sh /tmp`.

### `this Node cannot limit memory`

The Node has no control groups for sessions, so `--memory` and `memory` in the machine settings are refused and nothing was started. If the reason is `kleya-noded has no control group of its own`, [add the units](nodes.md#nodes-that-you-set-up-or-launched-earlier). macOS and most containers cannot limit memory. Leave the setting out there. If every session is refused, also without `--memory`, the machine settings have a `memory` from a time when the Node could limit it: [replace them](nodes.md#persistent-machine-settings-remotemachine) with the same document without `memory`.

## `kleya node revoke` exits `1`

The Node is revoked, but you agreed to end its access to your Spaces and that is not complete. stderr names each Space with the reason and the command:

- **`whether node … has access is not known`:** the root key could not be unlocked, the store did not answer in time, or a record could not be read. Fix the cause, for example unlock the key store, and run the command. If the reason is `unknown-key`, an access record is missing: see [A host cannot get the new keys](#a-host-cannot-get-the-new-keys).
- **`was not revoked`:** nothing was changed. If [hosts cannot get the new keys](#a-host-cannot-get-the-new-keys), decide about them first.
- **`whether node … has lost its access is not known`:** the change was sent to the bucket and nothing said whether it arrived. Run the command, which is safe if it did.
- **`has no access any more, but the steps named above are left`:** run the command to finish them.

## `kleya library check` refuses a Library (exit `2`)

The message names the file or entry and the rule. The [Library Guide](library.md) explains the rules. These need more than a change in the text:

- **`is writable by its group or by others`:** Git and some archives create such files with a permissive `umask`. Run `chmod -R go-w <directory>`.
- **`the Library is in the Space that is mounted at …`:** Copy the Library to a directory outside the Space, for example `~/.config/kleya/libraries/<name>`.
- **`fetches a program without an exact version`:** Name an exact version in `args`, or set `floating = true` for this server.
- **`omp leaves out the header …, because it is empty`:** Give the header a value, or give the server a `harnesses` list without `omp`.
- **`antigravity reads only literal headers`:** Give the server a `harnesses` list without `antigravity`. If Antigravity CLI needs it too, add a second server with a `command` and `harnesses = ["antigravity"]`, which gets the credential in `env`.

## Kiro does not start the servers of a Library

If `kleya library status` warns that `mcp.json` has a comment, a trailing comma or a byte order mark, remove that from the file. The engine V2 of Kiro CLI, which it uses for `--no-interactive`, ignores all of such a file and does not say so. `--v3` reads it. See [Kiro](library.md#kiro).

## `kleya library creds sync` sends nothing

- **`node 'dev' has another version of the Library` (exit `2`):** You changed the Library since you attached it, or the Node has another one. Run the `kleya library attach` of the message, then repeat `creds sync`.
- **`the Node did not take the credentials` (exit `74`):** The message ends with the reason. If another Library is attached, somebody has changed it while the question waited: run `kleya library status --node dev`, then repeat. If the request took long, repeat it.
- **`kleya-noded on this Node cannot take secrets` (exit `74`):** You have allowed another version with `KLEYA_ALLOW_REVISION_MISMATCH=1`, and the one on the Node is too old. [Update the Node](nodes.md#updating-revoking-and-terminating-nodes).
- **The credentials were sent, but a server still lacks its login:** Start the harness again, because a program gets only what was there when it started. See [Send credentials to a Node](library.md#send-credentials-to-a-node).

## `kleya library attach` or `detach` is refused (exit `2`)

Nothing was changed on that Node. Each `conflict` row names the item and the reason:

- **`exists already and was not written by Kleya`:** You or a harness have a skill or server of this name. Rename or remove it on the Node, or rename it in the Library. `--force` never replaces it. A server in `~/.omp/agent/.mcp.json` counts too, because Kleya's in `mcp.json` would hide it from OMP.
- **`cannot be parsed or has duplicate keys`:** Repair the file. The harness probably cannot read it either.
- **`cannot be parsed` for `~/.omp/agent/mcp.json`:** This file must be plain JSON, also if it looks right to you: OMP ignores all of it for a comment or a trailing comma, and part of it for a byte order mark. Remove them.
- **`has mixed line endings or scattered dotted keys`:** Kleya could not write this TOML file back unchanged. Use one kind of line ending, and put dotted keys of one table next to each other.
- **`leads through a symlink or is no regular file`:** Replace the link by a real directory or file. For `~/.omp/agent/.mcp.json`, you can also move its servers to `mcp.json` and remove the link: Kleya cannot see which of them it would hide from OMP.
- **`exists beside another configuration file of the harness`:** Keep only one of `opencode.json` and `opencode.jsonc`.
- **`is set by the machine settings of the Node`:** Remove the file or variable from the document of `kleya node configure`.

If the reason is `the index is not valid at column …`, the `kleya-noded` of the Node is older than your `kleya` and does not know a harness of the Library. [Update the Node](nodes.md#updating-revoking-and-terminating-nodes), or write a `harnesses` list without the new names into the Library.

`modified` and `missing` rows are items of Kleya that somebody has changed on the Node. Save what you need, and repeat the command with `--force`.

If a command exits `74` with `the earlier state is not back yet`, or every `kleya library` command for the Node names a file that cannot be parsed, a change was interrupted. Repair the file that is named and run `kleya library status --node <handle>`, which completes or undoes the change. Other commands work meanwhile.

If a command exits `74` with `another program is changing a Library in this home directory`, nothing was changed. The `kleya-noded` of the Node waited five seconds for the other program, which can also be another `kleya library` command for the same Node. Repeat the command.

## `kleya library use` is refused (exit `2`)

Nothing was changed on this machine. Each `conflict` row names the item and the reason. The reasons are those [of a Node](#kleya-library-attach-or-detach-is-refused-exit-2), and in addition:

- **`exists already and was not written by Kleya`:** You have a skill, server or directory of this name. Rename or remove it, or rename it in the Library. To leave out the harness that is in the way, name the others with `--harness`. If a `kleya-noded` on this machine has the same Library from somebody else, use it only once.
- **`leads through a symlink, is no regular file, has a second hard link or cannot be written`:** For a symlink, stderr shows where it leads. If Kleya may write there, add `--follow-links`. It never writes into a mounted Space or into a directory of another user. A file with a second hard link must become a file of its own, for example with `cp`.
- **`moves the files of a harness to where Kleya cannot follow`:** The row names a variable. Set it to an absolute path, or unset it. For the variables of OMP, unset them or leave OMP out with `--harness`.

`modified` and `missing` rows are items of Kleya that somebody has changed. Save what you need, and repeat the command with `--force`.

With `--project`, there are more reasons:

- **`exists already and was not written by Kleya`:** The project has this file, and Kleya never changes one there. Leave out its harness: name the others with `--harness`. If the project is a copy of one with a Library, the files can be from Kleya, and stderr says so. Delete them.
- **`is or was in the repository of the project`:** A commit has a file in this place, perhaps on another branch or an old one. Kleya would hide or replace it. Name the other harnesses with `--harness`, or rename the skill in the Library.
- **`is hidden by a skill of the user with the same name`:** Claude Code would use your own skill. Rename one of the two, or leave out `claude-code`.
- **`the history of the repository ... cannot be searched`:** The message ends with the reason. A clone that was made with `--filter=tree:0` lacks what Kleya has to look at: run `git fetch --refetch --filter=blob:none`, or make a full clone. `takes longer than 60 seconds` means that the repository is too large.
- **`is a repository of its own, such as a submodule`:** Kleya would have to put files into another repository, for example a submodule at `.agents`. Name the harnesses that do not use this directory with `--harness`. If the submodule is not checked out, the message is `is or was in the repository of the project`.
- **`git is needed` or `jj is needed`:** The project is a repository, and the program is not in your `PATH`.
- **`is your home directory or above it`,** **`is in the Space`** and **`is in the local copy`:** This directory cannot be a project. Go to another one, or name it with `--project=DIR`. In a Space, start your agent with [`kleya library run`](library.md#use-it-for-one-session).

If it exits `74` with `another program has added ... to the repository meanwhile`, a program such as `jj` has recorded a file while Kleya wrote it. The files are gone again. Do what the message says, and repeat your command. `jj` also keeps the files in its history of operations, and `use` refuses them as long as they are there. The two commands in the message delete that history, so you cannot `jj undo` anything from before. Your commits stay.

If a command exits `74` with `another program is changing a Library in this home directory`, nothing was changed. Wait for the other `kleya` and repeat it. If the reason is `the file system of the home directory has no locks`, Kleya cannot work there, because two commands at once could damage your settings.

If the reason is `... must be a directory of your own user with mode 0700`, somebody has changed the directory in which Kleya keeps its record. Look at who owns it, and take the rights of others away with `chmod 700`.

## `kleya library run` is refused (exit `2`)

Nothing was started. If the reason is about the Library itself, see [`kleya library check`](#kleya-library-check-refuses-a-library-exit-2). Otherwise:

- **`cannot get a Library for one process`,** **`is no harness that can get a Library`** and **`this is version 2 of opencode`:** Only `claude`, `opencode` 1 and `codex` can. For the others, use the Library on [this machine](library.md#use-it-on-this-machine) or in [the project](library.md#use-it-in-one-project).
- **`does not say which version of opencode it is`:** `opencode --version` failed, took longer than 10 seconds or printed something else. Run it in the same directory.
- **`OPENCODE_CONFIG_DIR is set`:** OpenCode takes only one such directory, and Kleya needs it. Unset the variable for this command: `env -u OPENCODE_CONFIG_DIR kleya library run ...`.
- **`codex cannot get the skills`:** Add `--without-skills`, or use the Library on this machine, which gives Codex the skills too.
- **`would mix the two`:** The file that is named has a server with the same name as one in the Library. Codex and OpenCode would start one server with settings of both. Rename one of them. If the message names `OPENCODE_CONFIG_CONTENT`, the server is in the value of this variable.
- **`nobody can tell whether it has a server of the same name`:** The file or variable that is named cannot be read. Repair it.
- **`is no program in PATH`:** Install the harness, or write its path. Kleya skips relative directories in `PATH`.

## A server on this machine does not get its credential

**`kleya library use` leaves the server out** and exits `1`. stderr has the reason:

- **It is not stored:** Store it with the command in the message, and run `use` again.
- **`a harness would have to keep the value of ... for a header`:** `use` gives secrets only to servers with a `command`. Start `claude` or `opencode` 1 with [`kleya library run`](library.md#credentials-on-this-machine).
- **Another source comes first:** A preset such as `github`, a plugin or a line in `[credentials]` supplies this name anew each time, and that needs you. Use `kleya library run`, or store the secret under another name.

**`use` or `run` exits `10`.** You did not allow it, or there is no terminal. Only a person at a terminal can. No option does, and an approval for Nodes does not count here.

**`use` exits `74` with `nobody was asked whether the server ... may get a secret`.** Another command changed the Library while you were asked. Repeat your command.

**The harness says that the server did not start.** Run `kleya library status --here`, which names the reason:

- **`macOS has to ask whether this version of kleya may read ...`:** This can happen after an update. Run `kleya library status --here` in a terminal window on the Mac, and allow it.
- **`is not stored on this machine any more`:** Store it again under the same name. You need no `use` for that.
- **`missing-command`:** If it names a server that you have allowed, `kleya` may have moved. Run `kleya library use` again with the same Library.
- **`drifted`:** Files of the Library were changed. Run `kleya library use` with `--force`.

A harness of `kleya library run` is not in `status`. `the harness of this run has ended` on stderr of the server means that a program used an entry of an earlier run. Start the harness again with `kleya library run`.

**The server starts, but does not find your project, or a program.** A server with a secret starts in an empty directory. Give it the project with an argument or a `cwd`, if it does not ask the harness. Its `PATH` lacks relative entries and `node_modules/.bin`, so install the program elsewhere.

## The record of `kleya library use` cannot be read (exit `74`)

`kleya library use` keeps a record of what it wrote in `~/.config/kleya/in-use/user/`, and for a project in `~/.config/kleya/in-use/projects/`. If that record is damaged, Kleya changes nothing, because it no longer knows which entries are yours. If a newer `kleya` wrote it, use that version again. Otherwise clean up by hand:

1. End your harnesses, and copy `~/.config/kleya/in-use/` to a safe place. It can hold secrets from your settings.
2. Each file in its `originals/` is a configuration file as it was before the first `use`. The names say nothing, so look inside. If you changed nothing since, copy it back over the file of the harness. Otherwise remove the servers of the Library from that file.
3. Delete the skills of the Library, and `kleya-library`, from the `skills` directories of your harnesses. `kleya library check` prints where each harness gets them.
4. Delete `~/.config/kleya/in-use/`, and run `kleya library use` again.

## `kleya update` issues

- **Exit `2` in non-interactive shells:** `kleya update` refuses to prompt when stdin is not a terminal; pass `kleya update --yes` (or `--check` to inspect only).
- **Package-managed binary:** `kleya update` refuses to overwrite executables managed by Homebrew, Nix, snap, or read-only system directories like `/usr/bin`. Update via your package manager instead.
- **`release … does not contain, or lists no digest for: …` (exit `74`):** The release has no archive for a binary installed in `bin_dir`, so nothing was replaced. The named binaries speak one protocol revision with `kleya`, and a partial update would leave them unable to work together. Wait for a complete release or name another with `--version`. If you no longer want the binary, delete it from `bin_dir` and run `kleya update` again.
- **`Replaced: … Not replaced: …` (exit `74`):** Replacing the binaries stopped part way, for example because a directory is in the place of one. Remove the cause given at the start of the message and run `kleya update` again. It replaces only what is not yet at the new version. `kleya` is replaced last, so `kleya --version` shows the old release until then.
- **`… cannot be updated: trusted …` (exit `74`):** A binary in `bin_dir`, or the directory itself, fails the [trust checks](#trusted-bin_dir-and-plugin-permission-errors), so it was not run to learn its version, and nothing was replaced. Fix its permissions or delete it.
- **`kleya-spaced` is marked `stage-only`:** This is no error. A Space that is mounted goes on with the old `kleya-spaced`, so that your programs are not interrupted. Unmount it and mount it again to use the new one. If the release notes ask for it, peers cannot fetch from a mounted Space until you do, and read from S3 instead.
- **The old `kleyad` still runs after `kleya update`:** It stays while something uses it, such as a mounted Space. Run `kleya daemon stop` when you are ready. On a Node, run `sudo systemctl restart kleyad` instead.
