# Changelog

## Unreleased

**A Node that refuses a command says so at once.** If a program could not start on a Node, for example because the `cwd` of its machine settings was gone, `kleya` waited 30 seconds and then reported a stream that did not open. It now ends at once with the reason of the Node. The same holds for `node apply`, `node configure` and `node copy`: a copy that fails half way on the Node now gives the reason of the Node and not a broken stream. If the connection to the Node ends while a program runs, the message says that instead of `early eof`, and the output that has arrived by then is still shown.

**`kleya launch` refuses a name that is taken.** A second `kleya launch --name dev` moved the name to the new Node without a word, so `kleya terminate dev` ended the newer one. Now nothing is started, and the command exits `2`, if a Node on your host has the name, or one in the account and region that has not ended. Choose another name. If the Node on your host is gone, `kleya terminate dev` frees it. See [Names of Nodes](docs/cli-reference.md#names-of-nodes). `kleya node enroll` refuses a handle that is paired with another endpoint, which it ignored before.

**A Node that has ended gives up its name at once.** AWS lists a terminated instance for about an hour. If a new Node had the same name, a command that named it on another host failed with exit status 4. It now finds the new one, and `kleya list` shows `Terminating` for an instance that shuts down, which was `Stopping`. Update `kleya` and `kleya-node-aws` together with `kleya update`: an older `kleya` cannot read the new state and fails with 74.

**`kleya terminate` also finishes a Node that is gone.** If its machine does not exist any more, for example because AWS took a spot instance back, the command asks whether to remove the record on your host, and the name is free again. It keeps the record if the provider looked in another account or region, or if the record is less than 10 minutes old, and [says why](docs/troubleshooting.md#kleya-terminate-keeps-the-record-of-a-node-exit-3). `kleya list` and `kleya status` suggest this command in place of `kleya node revoke`.

**Breaking change.** `kleya terminate` prints `terminated: id=<id> name=<name>` in place of `terminated <id>`, or `gone: id=<id> name=<name>`. With `--yes` it now also asks the provider about the Node first, and fails if there is no answer. `kleya launch` on AWS starts nothing if AWS does not name the account of your login. Update `kleya` and `kleya-node-aws` together with `kleya update`.

**`kleya terminate NAME` ends only a Node with exactly that name.** On AWS, `*` and `?` stood for any characters, so `kleya terminate 'dev*'` ended the Node `devbox`. Every command that takes a Node now wants its ID or its exact name. An ID that cannot be looked up, for example because AWS throttles, ends the command and is no longer taken for a name. The question of `kleya terminate` shows [the ID and the name](docs/cli-reference.md#kleya-terminate) of the Node, and the command refuses a Node that this host knows from another provider, and a machine that Kleya does not manage. `kleya launch` on AWS refuses a `--name` that looks like the ID of an instance. Update `kleya` and `kleya-node-aws` together with `kleya update`.

**`pnpm install` and `uv sync` take seconds in a Space, `cargo build` is faster, and their files are not encrypted.** For programs in `kleya space exec`, pnpm from 11.23, uv from 0.11.25 and Cargo from 1.91 on now keep packages, virtual environments and build files [on the disk of the host](docs/spaces.md#packages-and-build-files-outside-the-mount), in `~/.cache/kleya/workspaces/`, or below `XDG_CACHE_HOME`. `node_modules/` and `.venv` have links to them, and `target/` has the finished programs of Cargo. What changes for you:

- **These files are not encrypted,** unlike those in the mount. For Cargo this is your compiled code, with what a build embeds. Other users cannot enter the directory, but whoever gets the disk can read it. `store_dir` does not move it, and refuses a place inside it, because the store would be deleted with it.
- **They are deleted** when the Space is unmounted or its access ends, and when another host takes the workspace. Install again after the next mount, and the first build compiles everything.
- **The next install deletes a `node_modules/` or `.venv` that is in the mount.** `kleya space exec` names it on stderr before that.
- **Scripts find no `target/*/deps` and `target/*/build` any more.** `target-dir = "target"` under `[build]` in `.cargo/config.toml` brings them back.
- **A build script that starts another Cargo** for the same workspace could wait for ever. `kleya space exec` leaves Cargo in the mount if it recognizes one, and says why. On Linux it names a build that [hangs all the same](docs/troubleshooting.md#cargo-hangs-or-build-files-are-missing-in-target).
- **Your own settings win.** If you or the project have chosen a place for packages or build files, nothing changes for that tool. If `kleya space exec` cannot tell, for example in a project with more than 512 directories with files of the tool, it says so and leaves the tool alone.

To keep everything in the mount, use `kleya space exec --no-host-files`, or [`host_files`](docs/configuration.md#per-space-configuration-configkleyaspacesnamejson) in the settings of the Space. `kleya space status` shows what the files take, and `kleya space scratch clean <name> --host-files` deletes them without an unmount. A `kleya-spaced` that has the Space mounted during the update goes on without them, and `kleya space exec` says so. Git in a Space no longer shows a `.venv` that is a link.

**You can choose the disk for the local store of a Space.** Set `store_dir` under `[spaces]`, or `[spaces.<name>]` for one Space, in `config.toml`. Kleya records where a store is, so a changed line or a disk that is not connected stops a mount with a message instead of beginning an empty store. If the Space is mounted and you only renew its grant, a changed line is a warning. `kleya space mount` says where it makes a new store, and `kleya space status` shows the place. `kleya space store move <name>` moves a store that exists, with every edit in it, to the place that the configuration names. It deletes the old store only after it has compared the copy. See [Put the local store on another disk](docs/spaces.md#put-the-local-store-on-another-disk).

**Breaking change.** `XDG_STATE_HOME` no longer moves the local store of a Space. `store_dir` under `[spaces]` in `config.toml` does. If you have set the variable for `kleya`, also in a shell function or alias:

1. Before the update, run `kleya space unmount <name> --offline` for each Space, with the variable set as usual.
2. After the update and **before the first mount**, add these lines to `~/.config/kleya/config.toml`, with the value of the variable in place of `/Volumes/usb/state`:

   ```toml
   [spaces]
   store_dir = "/Volumes/usb/state/kleya/spaces"
   ```

3. Run `kleya space mount <name>`. It goes on with the store where it is, and `kleya` no longer needs the variable. To move the store elsewhere, change the line and run `kleya space store move <name>`.

If you mount without the line, and `kleya` sees the variable, it stops and shows the line. If it does not see the variable, it makes a new store and prints where. Your old store is not touched. To use it, unmount the Space without `--offline`, add the line, and mount again. Edits in it that were not in the bucket are then in quarantine, because the first mount has taken their workspace over. The mount names them, and `kleya space quarantine restore` brings them back.

**A mount right after an unmount works.** `kleya space mount` failed with `did not start within 5s` if the `kleya-spaced` of the unmounted Space had not quite ended. It now waits for that one, and for an unmount that is still under way, for up to 30 seconds. Until now it could fail there with `kleya-spaced is stopping`. `kleya space attach --node` waits in the same way for an unmount on the Node. If `kleya-spaced` cannot start, the command says why at once.

**Ctrl-C ends every wait of `kleya space`.** If `kleya-spaced` ran and did not answer, or a key store waited for you, Ctrl-C did nothing. The same was true of `kleya cap list --node`, of `kleya cap disable --node`, and of `kleya space store move` while an unmount was under way. They now end at once with `130`. `kleya space mount`, and `kleya space recover` at its question, exited `10` after Ctrl-C, and now exit `130` as well. `kleya space attach` and `kleya space creds` keep `10`. Ctrl-C right after a command was started ended `kleya` by the signal, without an exit status of its own, and now counts like a later one.

**Proposed commands work as they are printed.** Messages left out the `--config`, `--profile` and `--region` that you gave, so the command that `kleya space exec` proposed could mount the Space with another configuration. Every command that `kleya` proposes for this machine now repeats them right after `kleya`, also `connect with:` on stdout of `kleya launch`. Without these options nothing changes. A script that reads that line has to expect them.

**Ctrl-C ends `kleya space mount`, `unmount`, `daemon stop`, `ws attach`, `ws release` and `kleya cap disable spaces` while they wait.** They ignored it until `kleya-spaced` had answered. They now exit with status 130 and say what `kleya-spaced` still completes.

**A Node keeps its grant right after an attach.** `kleya node harness --space` that followed another one at once could hear that the Space was not attached, and gave the Node a new grant, which could allow less. If a Node does not say what it has of a Space, `kleya` now says why it signs a new grant.

**Edits in quarantine are named.** If edits of a host are in `ws/.quarantine/` and not restored, `kleya space mount`, `ws attach`, `attach --node`, `node harness --space` and `status` now say so on stderr, with the commands that [bring them back](docs/spaces.md#getting-edits-back-from-a-quarantine). `status --json` has them as `quarantines`. Only `unmount` mentioned a quarantine until now.

**A restore of a quarantine is faster, and says how far it is.** `kleya space quarantine restore` read every file from the bucket, also on the host that had them all in `ws/.quarantine/`. It now reads them from the disk there. Other hosts ask for more at once. Progress is on stderr.

**An AWS login that has expired is named.** `kleya space` and `kleya status` said only `dispatch failure`. They now say `the AWS login has expired` or `there are no AWS credentials`, since when nothing was stored, and the command that helps, for example `aws sso login --sso-session corp`. Refused access, a wrong clock and a network that is down have words of their own. `kleya-spaced` goes on by itself after the login, also if the old one was ended early.

**`kleya status` shows at a glance how your machine and all paired Nodes are.** It asks them at the same time, needs no cloud login and changes nothing. Problems come first, each with what helps: access to a Space that ends within two hours, edits that are not stored, a bucket that a Space no longer reaches, a daemon of another build, and a disk or memory of your own machine that is nearly full. It exits with `0` if all is well, `1` for a problem and `74` if something could not be asked. See [See how all Nodes are](docs/nodes.md#see-how-all-nodes-are).

**`last_applied` of a host that is limited to workspaces no longer hides a failure.** `kleya space status` showed the later of two times there: when the host last had the shared data, and when it last had what others contribute. It now shows the earlier one.

`kleya space mount` now says at once, with exit status 2, if a Linux machine [can never mount a Space](docs/troubleshooting.md#this-machine-cannot-mount-a-space), for example in a container, and signs no grant.

**One command makes what EC2 Nodes need in an AWS account.** `kleya node provider setup aws` makes the KMS key, the IAM role and the instance profile with which a new Node pairs by itself. It shows a plan and asks first. See [AWS Setup](docs/aws-setup.md). With `account_id` in `[providers.aws]`, every command refuses to work in another account.

**Breaking change.** `KLEYA_AWS_ENROLLMENT_KEY_ARN` and `KLEYA_AWS_ENROLLMENT_PROFILE_ARN` have no effect any more. To go on using the key and instance profile that you made yourself, set `enrollment_key_arn` and `instance_profile_arn` in `[providers.aws]` to the same values. Without them, `kleya launch` looks for those of a setup, and exits `2` if there are none.

**`--region` and `--profile` count for every command.** `kleya node exec` and other commands that had to pair a launched Node first asked the provider without them, so the pairing used the wrong profile or failed. `kleya cap … --node` and `kleya space … --node` did not even use the table of the provider in `config.toml`.

Reading a small file over a slow connection no longer takes seconds while other files of its directory are fetched ahead. When a source turned out to be slow, `kleya-spaced` asked it for fewer chunks at once, and a read then had to wait until several of the requests that were already running had ended.

**Update `kleya` before `kleya-spaced`.** A `kleya` from an earlier release cannot read what a newer `kleya-spaced` says about its host, and fails with exit status 74 when it mounts or attaches a Space there or shows its status. It also refuses a configuration that has `[spaces]`, so add that after the update.

**`--preset NAME` gives one program on a Node a secret that you keep on your own machine**, for example `kleya node harness dev --pty --preset agent -- claude`. `kleya node exec`, `terminal` and `apply`, `kleya connect` and `kleya launch` have it too. `kleya creds store` keeps the secret, `kleya` asks before it sends it, and `kleya creds status` lists the Nodes that got it. See [Secrets for one program](docs/credentials.md#secrets-for-one-program), also for what a Node can do with it. With `--space`, a Node that an earlier release launched refuses it and has to be launched again.

**`kleya creds approve NAME` lets Kleya send a stored secret to your Nodes without asking each time**, for 12 hours or `--hours` 1 to 168. It covers Nodes that this machine has launched or launches, and only the value that is stored now, so an agent or a script can replace a reclaimed Node while you are away. You give it at a terminal, and `kleya creds approve --end` ends it early. See [Approving secrets in advance](docs/credentials.md#approving-secrets-in-advance), also for what it does not protect against.

**`--memory SIZE` limits the memory of one session on a Node**, for example `kleya node exec dev --memory 8GiB -- cargo build`. `kleya connect`, `kleya node harness` and `kleya node apply` have it too, and `memory` in the machine settings sets it for every other session. A Node that cannot limit memory refuses both with exit status 2 and starts nothing. [Nodes launched earlier](docs/nodes.md#nodes-that-you-set-up-or-launched-earlier) need two systemd files for it.

**`kleya space artifact list` leaves out the files in which macOS keeps extended attributes.** They are named `._<name>`, and macOS makes them by itself. A file of your own with such a name is still listed.

`kleya space attach --node` right after an unmount on that Node no longer ends with exit status 74, because `kleyad` forwarded it to the `kleya-spaced` that was ending. A `kleyad` that hangs no longer keeps an unmounted `kleya-spaced` running, which blocked the next mount.

If a Node never connects and its programs have `s3://` addresses in your configuration, `kleya launch` says that the role of the Node may not be allowed to read them. A command that was declined or interrupted names `--yes` only if it has that option.

**`kleya launch --backend NAME` chooses how a compute provider runs a Node.** `kleya-node-aws` has one backend, `ec2`, and launches as before. `kleya list` now shows the backend, size, market, start and end of each Node, so scripts that read its columns have to be adjusted, or use `--json`.

**Update `kleya-node-<provider>` together with `kleya`.** With a provider plugin from before this change, `kleya launch` starts nothing and exits with status 74. The new `kleya-node-aws` refuses a launch by an older `kleya`. Authors of plugins find what to add in the [wire contract](docs/nodes.md#wire-contract).

## v0.1.0-rc.8

**`kleya update` now updates every Kleya binary you have installed.** It looked for `kleyad`, `kleya-noded` and `kleya-spaced` under archive names that releases do not use, left them unchanged and reported success. It now finds them, compares each by its own version, and replaces them even if `kleya` itself is current. All new binaries are verified and tried before the first is replaced, `kleya` last. A release that lacks an installed binary is refused with exit status 74, and nothing is replaced. **A `kleya` from an earlier release cannot find these archives, so run `kleya update` a second time after updating from it.**

`kleya update` takes the binaries from `capabilities.bin_dir`, wherever `kleya` itself is. `--check` prints one line for each binary. `--json` also works without `--check`, prints one plan and sends all messages to stderr, and `blake3` is null for a binary that is unchanged.

`kleya cap enable`, `kleya cap update`, `kleya node provider enable` and `kleya node provider update` replace a binary of another version, and say whether they installed it, replaced it or found it current. They used to report `updated` without having replaced anything. They also install into an ordinary `0755` directory. Asking them for a binary Kleya does not publish exits with status 2. `kleya cap update --node` exits with status 2 and sends nothing if there is no local binary the Node can run, and `kleya cap enable --node` says when it pushed none.

`kleya-noded`, `kleya-node-aws` and `kleya-enroll-aws` answer `--version`, as the other binaries did.

**Breaking change.** Spaces created by an earlier release cannot be attached. Copy your work out with the earlier release first, then [move it to a new Space](docs/troubleshooting.md#missing-field-key_id-when-attaching-a-space).

Records in a Space's bucket now count only if the object store received them while their writer's grant was live. What was written then stays readable after the grant expires. Shared records need a writer grant that is not limited to workspaces. Each host remembers the newest lease it has accepted for each workspace and refuses an older one. A host's wrong clock no longer affects stored records. S3 directory buckets are refused. [`kleya space recover`](docs/spaces.md#checking-and-repairing-stored-records) checks the records of a Space, accepts a copied bucket and replaces a refused lease.

**`kleya node update` now updates `kleyad` as well.** It brings `kleyad`, then `kleya-noded`, on a paired Node to the revision of your `kleya`, whatever revision the Node runs and without `KLEYA_ALLOW_REVISION_MISMATCH`. The new `--core-binary FILE` names a `kleyad` built for the Node, as `--binary FILE` does for `kleya-noded`. The Node accepts the binary only inside an authenticated session, checks its digest and revision, and restarts into it. `kleya` waits up to four minutes for the Node to return, and the Node [puts the previous `kleyad` back](docs/nodes.md#updating-revoking-and-terminating-nodes) if the new one fails or is not confirmed. After `kleya update`, run it for each Node before any other Node command.

**`kleya node update` and `kleya cap update nodes --node` can now restart `kleya-noded` on a launched Node.** systemd refused it, so both commands put the previous `kleya-noded` back and exited with status 74. New Nodes have a sudo rule that lets `kleyad` restart capability services and nothing else. A Node launched earlier needs no change unless you removed the passwordless sudo of `ec2-user`. [Launch it again or add the rule](docs/nodes.md#letting-kleyad-restart-services) in that case, and on Linux hosts you set up yourself. If a pushed capability cannot be started, `kleyad` puts the previous binary back, starts it again, and says whether the service runs. `kleya cap enable --node` leaves a service alone that is enabled and runs, and it and `kleya cap disable --node` name the command to run on the Node if `kleyad` may not make the change. `kleya cap enable spaces --node` and `kleya cap update spaces --node` no longer exit with status 74 after they have replaced `kleya-spaced`.

Resizing the terminal no longer breaks a `kleya connect` or `kleya node harness --pty` session. If the size changed just as a message from the Node arrived, or as the program ended, the session could fail or hang.

**Breaking change.** The `kleya/core/1` handshake now also covers the QUIC connection it runs on. A Node built before this change cannot complete it and cannot be updated remotely. Relaunch such a Node, or replace `kleyad` on the host.

**`kleya node revoke` now takes effect on your host first.** It stores the revocation, closes every session with the Node and refuses the Node from then on, and only then tells the Node. It therefore works when the Node is offline or does not answer, and exits with the new status `76` in that case. Repeat the command to tell the Node again. `--json` prints the result. Every other command that needs a paired Node refuses a revoked handle with status 2. See [Revoking a Node](docs/nodes.md#revoking-a-node).

A Space no longer hangs while it is unmounted if your `PATH` has a directory in that Space, for example of an activated virtual environment.

**`cp -R <directory>/. repo/.jj/repo/` works on macOS 15**, and so does `cp -Rp` on every system. Both set the mode or times of the directory that they copy into, and a Space refused that for `repo/`, `repo/.git/`, `repo/.jj/repo/`, `ws/` and its root with `Read-only file system`. New repositories of a Space also have Git and `jj` ignore `._*`, the files in which macOS keeps extended attributes.

**What programs write just before a grant ends is no longer lost if saving it takes long.** At the end of a grant, the kernel had 10 seconds to hand over what programs had written, and the rest was gone without a word. It now begins two minutes before the end and has 45 seconds after it. The keys for the bucket and for sessions still go at the end of the grant, and files of the Space can no longer be read from then on. If something could not be saved, `kleya space status`, `mount` and `unmount` say so. [When the grant expires](docs/spaces.md#when-the-grant-expires) has the details.

**A program can no longer hang for good on a Space that was unmounted by force.** On Linux, a program with unsaved data on such a mount could not be killed, and every `sync` on the host hung with it. This happened after `kleya space unmount --force`, at the end of a grant and after a crash of `kleya-spaced`. The program now gets an I/O error at once. That needs Linux 6.5 and the right to run `tee` with `sudo`; otherwise Kleya has the kernel give up the data and [tells you](docs/troubleshooting.md#programs-or-sync-hang-after-a-space-was-unmounted-by-force) if a program still waits. `kleya space status --json` has it as `stuck_mount`. On macOS, `kleya space mount` now waits long enough to remove the mount that a crashed `kleya-spaced` has left. A mount whose server still runs is not removed by force.

A mount of a Space that lost its server can no longer make a later one report a failed write on Linux. If the new mount got the same port, `kleya space ws release` could fail once although nothing was lost.

A Node that your host controls can no longer open sessions with a `kleya-noded` on your host. Only the controller of a host can.

**Unmount and remount your Spaces after updating `kleyad`.** `kleyad` now gives a peer that has not authenticated only 64 KiB of buffer, one stream and a short time to do so, and closes the connection otherwise. It ignores a source for up to a minute after 1,024 failed dials. A `kleya-spaced` from an earlier release does not report its peers as authenticated, so a Space mounted before the update keeps working for you but serves no peers, which read from S3 instead, until you [mount it again](docs/spaces.md#garbage-collection-unmounting-and-daemon-lifecycle).

`kleyad` on newly launched Nodes is limited to half of the instance's memory and [restarts if it exceeds it](docs/troubleshooting.md#kleyad-on-a-node-restarted-with-oom-kill). A daemon that cannot accept a local client, for example because it is out of file descriptors, now tries again and keeps its sessions. It used to stop. When `kleyad` restarts by itself on a newly launched Node, the control sockets of the other daemons now stay in place. `kleyad` closes the connection of a local client that has read nothing for 30 seconds while data waits for it. It also exits, so that its supervisor restarts it, if its network endpoint closes unexpectedly.

When `kleyad` cannot connect to a peer, the error now names the reason.

When `kleyad` does not start, `kleya` now reports its exit status and how to see the reason. `kleyad` does not start if it cannot read one of its trust records, and names the file.

[`kleya space gc`](docs/spaces.md#garbage-collection-unmounting-and-daemon-lifecycle) keeps every object for at least 24 hours and is safe to run while workspaces are in use. A flush now checks that everything it uploaded is stored before it counts as done. `gc` and `unmount` exit with status 74 when they cannot confirm that data is safe, and unmount then keeps the Space's edits and leases. `kleya space recover` also finds workspaces whose stored data is incomplete, and `--ws` [restores a complete snapshot](docs/spaces.md#repairing-one-workspace). It lists the files that are lost, and `--accept-loss` keeps the damaged snapshot without them.

**Only the user who mounts a Space can use the mount.** Other local users and root are refused, so `sudo` commands and root services inside a mount fail with `Permission denied`. Setuid and setgid bits are dropped, and a file can be at most 16 GiB. On macOS the mount now uses a Unix socket. Unmount Spaces before you update, and mount them again afterwards.

**A change of a remote file in a Space now either happens completely or leaves the file alone.** Creating a file with a given size over one that existed filled it with zeros if its content could not be fetched, and now fails. A change that was still waiting for content went ahead after the file had been published to `artifacts/`, and is now refused with `Read-only file system`. Bytes of a write that had failed, for example because the disk was full, could show up in a file that grew later. Such a gap now always reads as zeros.

**One slow file no longer holds up a whole Space.** A Space now answers requests at the same time, so a program that waits for a file from S3 or a peer does not delay others that use files which are already there.

**A full disk no longer breaks a Space.** The chunk cache now leaves 5 % of its disk free, or 10 GiB if that is less, and makes room for your files. If the disk is full nevertheless, writes fail with [`No space left on device`](docs/troubleshooting.md#no-space-left-on-device-inside-a-space) instead of an I/O error, remote files stay readable although they cannot be cached, and files can still be removed. Renaming a file over another one no longer loses the other one if the disk is full. `df` shows the real size and free space of the disk. A full cache no longer slows down every read.

`kleya space unmount` now unmounts before it flushes, so that everything your programs wrote is stored. A busy mountpoint exits with status 74 and changes nothing. If the flush fails, the Space is no longer mounted but keeps its edits. When a grant expires, the Space is unmounted and its keys are removed from memory; [mount it again](docs/spaces.md#when-the-grant-expires) to go on with your edits. Attaching a workspace that the host already holds no longer replaces its files with the stored version. If a killed `kleya-spaced` has left its mount behind, `kleya space mount` removes it. `rm -rf` of a large directory in a mount no longer fails with `Directory not empty`. On newly launched Nodes, systemd gives a stopped `kleya-spaced` 90 seconds instead of 15 to store its edits.

**Edits in a Space now survive a restart.** Edits that are not in the bucket yet stay in an [encrypted local store](docs/spaces.md#what-stays-on-a-host) when `kleya-spaced` is stopped or killed, when the host restarts, and after `kleya space unmount --force` or `--offline`, all of which used to delete them. Mount the Space again to go on. If another host has taken a workspace meanwhile, your edits go to quarantine. They are stored in the bucket before the other host's version appears, so a crash in between loses nothing. The host keeps the quarantine after an unmount too, which used to delete it.

- **Breaking change.** `kleya space unmount --force` and `--offline` keep unstored edits, and say so. To delete them, use the new `--discard`, which names what would be lost and asks.
- `kleya space status` shows for each workspace whether its edits are stored, and also works when nothing runs. `--json` adds `daemon_running`, `store_retained`, `store_flushed` and `durability`.
- A file that you move out of a workspace, or into an ignored directory in it, now keeps its content for as long as the host does. If you had not changed the file, it could become unreadable once garbage collection had removed its content from the bucket.
- What is only on this host in `repo/`, `artifacts/` or `shared/` now stays there after an unmount, and `status`, `unmount`, `ws release` and `kleya terminate` name it.
- `kleya terminate` asks if a Space on the Node may have unstored edits after a crash or restart of its daemon. It used to find nothing to lose.
- **Launch Nodes with Spaces again.** On a launched Node, nothing started `kleya-spaced`, and it could not reach `kleyad`. `kleya space attach --node` now starts it, and `kleyad` starts it after a restart of the Node if a local store is there.
- **Breaking change.** Unmount all Spaces with the earlier release before you update. This release does not read the local files of an earlier one, and you can delete the `run-*` directories that it left below `~/.config/kleya/spaces/<name>/`.

**Writing a large file into a Space on Linux no longer stalls.** From 8 MiB on, some of the writes that Linux sends at the same time were put off for 5 seconds, again and again, so a file of 100 MiB took a minute.

**What a program syncs in a Space now survives a power failure.** Kleya answered every write as if it were on the disk, although a power failure could still take it and leave files unreadable. It now syncs the local store before it answers `fsync`, and before it answers that a file was created, renamed or removed. Writes that a program does not sync need not wait for the disk. After a power failure, or if `kleya-spaced` is killed, only what was not synced can be missing. Many small files take longer to write if the disk is slow to sync. If the disk reports an error, writes fail until you [mount the Space again](docs/troubleshooting.md#every-write-to-a-space-fails-with-inputoutput-error).

**A host now notices within about 20 seconds that another one has taken its workspace.** It used to notice only at the next flush, so an idle host could go on writing for hours into a workspace that it no longer held. `kleya-spaced` now [checks each lease](docs/spaces.md#lease-heartbeats-and-offline-modes) every 20 seconds, makes a workspace that was taken read-only and moves its edits to quarantine.

- **`--lease-mode strict` now has an effect.** After 120 seconds without S3, also if the host slept meanwhile, the workspace is read-only and `kleya space status` shows it as `paused`. Its edits stay on the host, and it is writable again by itself once S3 answers and nobody has taken it.
- **Breaking change.** `kleya space mount` now defaults to `--lease-mode optimistic`, so that you can go on writing offline. Nodes stay `strict`. `kleya space ws attach` without `--lease-mode` takes the mode with which the Space was last mounted or attached on the host.
- **Breaking change.** [`kleya space exec`](docs/spaces.md#programs-in-a-workspace-that-was-lost) ends its program and exits with status 75 when the workspace is paused or was taken by another host, and does not start it if that is so already.
- A command for a workspace that another host has taken exits with status 75. It used to report that the workspace was not found.

**You can now get edits back from a quarantine with one command.** Until now you had to compare and copy files by hand, and could delete a quarantine only together with everything else that the host had not stored. The new [`kleya space quarantine`](docs/spaces.md#getting-edits-back-from-a-quarantine) works on one at a time.

- `list` shows the quarantines of all hosts, also of one that is gone, what is in them, and whether all of it can be read.
- `restore` brings the edited files back to a workspace that you hold. If somebody has changed a file since, that version stays, and yours is put beside it as `<file>.conflict-<host>`. The commits and branches of the quarantine appear below `space/<ws>@epoch-<N>/`. `--dry-run` shows what would happen.
- `delete` deletes one quarantine on this host and in the bucket, and asks first. With `--yes`, it refuses to delete commits or artifacts that this host has nowhere else, unless you add `--discard-commits`. After the last one, `kleya space unmount` deletes the local store as usual.
- `kleya space gc` now keeps the list of files that the edits in a quarantine started from.

**Edits in a Space are now stored in the bucket while you work.** They were uploaded only when you released a workspace or unmounted the Space, so losing the host lost all of them. Now each workspace is [stored in the background](docs/spaces.md#when-edits-are-stored), usually within half a minute, and later in a large workspace or on a slow connection. Programs do not wait for it.

- `kleya space ws flush <name> <ws>` waits until every edit made so far is stored.
- `kleya space status` and its `--json` have the new state `flushing`.
- Only files that changed since the last flush are read and uploaded. Every flush used to upload all files again that had been changed since the workspace was attached. A large file is no longer read into memory as a whole.
- If an upload fails, it is repeated by itself and goes on where it stopped.
- Ten minutes after its last change is stored, a file no longer takes space on the host outside the [chunk cache](docs/spaces.md#chunk-cache-and-disk-space). A full disk ends that wait.
- Files of 1,025 to 4,096 bytes are now stored as chunks of their own and no longer in the list of files, which every flush uploads. The first read of such a file on another host fetches it.

**Hosts now share branches, artifacts and `shared/`.** Commit to `main` on your laptop, and `main` moves on every other host that has the Space mounted, without a push or fetch. Tags, `jj` operations, files in `artifacts/` and everything in `shared/` are [shared in the same way](docs/spaces.md#branches-that-all-hosts-share) by every host with access to the whole Space. All of this used to stay on its host.

- If two hosts change a branch differently, the second value is kept as `space-diverged/<branch>-<host>` until you merge it. A branch that you have checked out does not move under your files. Files that differ are kept as `<name>.conflict-<host>`.
- **Breaking change.** Creating a file exclusively, `mkdir`, links, renames and removals in `shared/` are [decided by the bucket](docs/spaces.md#files-in-shared) and succeed on exactly one host. They take a request to the bucket, and still fail while offline.
- **Breaking change.** A host that is limited to workspaces with `--ws` can read `shared/` but no longer change it, except for claims. Its commits and artifacts reach others with its workspace.
- Connected hosts hear at once of a shared branch, `jj` operation or file that was stored. Others look every 30 seconds.
- `kleya space unmount` and `kleya terminate` also wait for shared data to be stored.
- `kleya space recover --shared` [repairs the shared data](docs/spaces.md#repairing-shared-data) if the bucket has lost it and no host has it any more. The plain check looks at it too.

**Agents on several hosts can now claim tasks.** Creating a file exclusively in `shared/claims/`, for example with `set -o noclobber` in a shell or mode `x` in Python, [succeeds on exactly one host](docs/spaces.md#claiming-tasks-in-sharedclaims), because the bucket decides it. Removing the file releases the task. It also becomes free when the grant of the host ends or is revoked, so an agent that is gone blocks nothing for good. Exclusive creation used to be decided by each host alone, so two could succeed. Files that a host already has in `shared/claims/` move to `shared/claims.local/`.

- While a host is offline, `shared/` now also refuses `mkdir`, links and removal, as it did exclusive creation and renames.
- `kleya space gc` deletes claims that ended, once their record is 30 days old. **Breaking change.** Its output has the new field `expired_claims`.
- Update `kleya` and `kleya-spaced` together on every host.

**A workspace now appears in the mount only when it is complete.** `kleya space ws attach` and `kleya space mount --ws` made it visible and writable before its files were loaded. A file written in that time could be deleted without a message, and one written after an attach that had failed was never stored. A program that looked for a file too early, such as an editor or an indexer, could make the kernel report that file as missing for seconds, or until something else changed in its directory, although it was stored. Files of a newly attached workspace are now found as soon as the attach succeeds. Unmount and mount your Spaces again after updating.

**Commits in a Space now reach your other hosts.** They existed only on the host where you made them until you pushed them. Now each host stores its commits, branches, `jj` bookmarks and artifacts with the workspaces it holds, and [every other host shows them](docs/spaces.md#commits-of-other-hosts), usually within a minute.

- `space/<ws>/<branch>` is a branch of the host that holds `<ws>`, and `space/<ws>/head` the commit that the workspace is at. Read and merge them like any remote branch. No host moves a branch of another. Artifacts of other hosts are in `artifacts/.ws/<ws>/`. A file in `artifacts/` is shared once it is renamed into place. One that was written directly to its path stays on its host, and `kleya space status` names it.
- The size of a workspace makes no difference to other hosts. They read what is new in its commits, branches and artifacts, and not the list of its files, which takes many megabytes in a large checkout. If part of that data is missing or damaged in the bucket, they go on to show the branches and artifacts that they had, and `kleya space status` says why.
- A workspace that another host attaches goes on with its branch, what was staged, an unfinished rebase and its `jj` operations. It used to come without them.
- `kleya space ws release` and `kleya space unmount` store the commits too, and fail if they cannot. The Space then stays mounted, so that you can repair the repository. `unmount --force` keeps the commits on the host instead.
- `kleya space status` shows when commits were last stored and applied, copies of branches that differed, and what stays on the host, such as tags and stashes. `--json` adds `durability.shared`.
- `jj` 0.39.0 or newer is needed to share `jj` bookmarks and operations.
- `kleya-spaced` now keeps the Git settings that a Space needs in every existing repository, and adds the format version and the extension for worktrees with relative paths. Your other settings and your comments stay as they are. **Git older than 2.48 refuses a repository with this extension**, so update Git on every host that uses the Space.
- A connected host that reads slowly or not at all no longer holds up the storing of your edits. If it has not taken a message after 5 seconds, its connection ends, and it finds the changes in the bucket.
- `kleya-spaced` takes much less memory on Linux machines with many processors: 1.2 to 1.4 GB instead of 5 to 6 GB with 100,000 files checked out. Nodes that are already launched [need a setting for that](docs/spaces.md#memory-of-kleya-spaced).
- [One agent can merge the work of the others](docs/spaces.md#merging-the-work-of-several-agents) on a Node of its own.
- On macOS, `git worktree add` now works in a Space. It failed with `Permission denied`.
- On macOS, reading files in a workspace no longer causes flushes. Programs that map files into memory, such as `git` and `jj`, made them count as edited.

**`kleya space ws release` no longer loses edits made while it runs.** It now stores what open files still had in the kernel's cache, and makes the workspace read-only before it reads the files. If it fails, you can write again. Files that stay open across a release and a new attach report `Stale file handle`. If another host has taken the workspace, edits made while that is being found out are kept in the [quarantine directory](docs/spaces.md#epoch-fencing-exitcode75--wsquarantine) too. Programs that change a file at several places at once, right after it was attached, no longer undo each other's changes. An attach that fails gives the lease back.

**Breaking change.** `kleya terminate --yes` no longer terminates a Node whose Spaces did not confirm that their edits are stored. It names them and asks, for at most 60 seconds, and exits with status 10 if there is no terminal. Scripts that accept the loss add `--discard-unflushed`. See [`kleya terminate`](docs/cli-reference.md#kleya-terminate).

**Text from a Node, a plugin or a bucket can no longer control your terminal.** `kleya` shows control characters and bidirectional controls in names, reasons and paths [as escapes such as `\u001b` and `\n`](docs/cli-reference.md#stream----json-output-contract), in results, prompts and logs. Text in any language is unchanged, `--json` still gives the exact values, and the output of `connect`, `node exec`, `node harness`, `node apply` and `space exec` is passed through as before. The daemons and `kleya-node-aws` escape their logs too. Logs, help and usage errors no longer have color.

`kleya` now checks every message it receives and refuses an invalid one with exit status 74, without quoting it. Two exit statuses change for scripts. An invalid reply of a compute or session provider returns 74 instead of 2. Output that cannot be written, for example into a closed pipe, returns 74 instead of 101, or instead of 0 for `--help`.

`node exec`, `node harness` and `connect` no longer lose the end of the output when the program that reads it is slow, such as a pager, and no longer report success if output was lost. They end when the remote program ends, without waiting for a key press or the end of the input.

**You can now end a host's access to a Space before its grant expires.** [`kleya space revoke`](docs/spaces.md#removing-a-member) ends every grant of one host, releases its workspaces and gives the Space new keys, so that others accept nothing that the host stores afterwards, and it cannot read what is written with the new keys. It can still read what was stored before. The host need not be reachable. Remove its access to the bucket as well. `kleya space members` lists who has access, and `kleya space rotate-keys` changes the keys without ending anyone's access. Neither command leaves a host behind without saying so.

**`kleya node revoke` now also offers to end the Node's access to your Spaces.** Once the Node is revoked, it looks for it in the Spaces configured on this host, names those in which it has access, and asks on a terminal. `--spaces` does it without a question, and `--json` then lists what became of each Space. The exit status is `1` if you agreed and a Space is left; `74` and `76` keep their meaning. Without a terminal and without the flag nothing changes. See [Revoking a Node](docs/nodes.md#revoking-a-node).

Commands for a Space now refuse a configuration file `~/.config/kleya/spaces/<name>.json` that is a copy of another Space's. They used to act on the Space named inside it.

**A Space can be read again after its access record is lost everywhere.** If the bucket, your machines and all hosts have lost the record, [`kleya space recover --lost-record`](docs/spaces.md#a-lost-access-record) finds the keys that stored files need and writes a new record. Nothing shows any more whom you had revoked, so it ends the access of every host, including those that are offline, and you attach again those that should have it. `--dry-run` shows what is lost and who last wrote each workspace. If nothing shows that a host still had access when it stored something, the command changes nothing until you have decided about it: `--keep` if it had access, or `--revoked` with the time when you had revoked it, so that what it stored afterwards does not count.

`kleya space attach --node` refuses a host that names another endpoint than the one it was paired with.

`kleya space mount`, `kleya space attach` and `kleya space creds sync` now read the bucket before they issue anything, so the machine with the root key needs `kleya-spaced` and access to the bucket for them too. Hosts check once a minute whether their access has ended.

**Files in a Space that are not on this host yet are now read faster.** `kleya-spaced` fetches the chunks that one read touches side by side instead of one after the other, fetches a chunk only once however many programs wait for it, and learns in the background what the bucket holds. Reading a large file that is already here no longer gets slower with its size. Hosts that have the same Space attached now [find each other by themselves](docs/spaces.md#where-file-contents-come-from) and read from each other before they read from the bucket. They were supposed to before, but nothing connected them. Update `kleya`, `kleyad` and `kleya-spaced` together on every host, restart `kleyad`, and mount your Spaces again.

**A Space now reads each file from the source that is fastest for you.** `kleya-spaced` measures how fast other hosts and the bucket answer, instead of always asking hosts first. If a source takes unusually long, it asks a second one as well and takes the first answer. Reading a large file from start to end fetches the next chunks in advance: with one request at a time over a connection with a 50 ms round trip, 18 MiB/s instead of 1.3. A slow link no longer cuts off chunks that are still arriving. Reads over 1 Mbit/s now finish in time.

**Reading many small files that are not on this host is faster.** `kleya-spaced` fetches small files that are stored close together with one request, and goes on fetching the files of a directory for as long as you read there. It used to stop after the first 32. A host whose connection breaks is dialed again at once instead of up to a minute later. Because of that, a host that is connected to others usually also notices within seconds, rather than up to a minute later, that the keys of the Space have changed.

To decide yourself, give hosts a site with `--site` on `kleya space mount`, `kleya space attach`, `kleya launch` and `kleya node harness`, and write [rules](docs/configuration.md#hydration-rules) for reading between sites. `kleya space status` shows each source and the chunk cache, in `--json` as `hydration`. Update `kleya` and `kleya-spaced` together on every host.

**Breaking change.** A Node can now change only the workspaces of a Space that you name. `kleya space attach --node` without `--ws` used to give it the whole Space; it now exits with status 2, signs nothing and names the workspaces that the Node holds. `--ws` can be given more than once, up to 64 times. The new `--shared-write` gives access to the whole Space, without a limit to workspaces, also for `kleya launch --space` and `kleya node harness --space`. Without it, `kleya node harness --space` gives access to `--ws`, by default `main`. See [What a Node may change](docs/spaces.md#what-a-node-may-change).

`kleya node harness --space` no longer replaces a live grant that allows what you ask for, so starting an agent does not shorten the Node's access or narrow it. It says on stderr what the grant allows. When this command or `kleya space attach` does replace a grant, stderr says what the Node loses. A Node stores the edits and commits of a workspace that the new grant leaves out before the grant takes effect, and keeps those that it cannot store. They could be lost before if a program had just written them. Unmounting such a Space no longer fails if everything of that workspace is stored.

**Breaking change.** `kleya space mount --ws` no longer limits your own machine to that workspace. `kleya space members` shows `workspaces=shared-write` instead of `all` for a host that may change the whole Space, and `shared_write` with `--json`. `kleya space status` shows what the grant of the host allows and when it ends, with `--json` as `grant`.

**`kleya space artifact publish` now makes a file appear only once it is complete, and `list` shows files in directories.** The command wrote to the final path, so that others could read half a file, a failed copy destroyed the earlier version, and the file stayed writable. A directory that you rename into `artifacts/` is now published with everything in it. `list` leaves out files that were [written directly to their path](docs/spaces.md#artifacts-and-shared) and says so.

Large files in a Space are now cut into chunks of 64 KiB on average, as documented. The chunks used to average about 25 KiB, which meant more requests for the same content. What is stored stays readable. Existing content is chunked anew when it changes.

Releases now carry the [agent skill](README.md#agent-skill-optional) as `using-kleya.skill` and its installer as `install-skill.sh`. No release up to `v0.1.0-rc.6` has them, so the documented `install-skill.sh` URL was not found. The installer now takes the skill from its own release. It used to ask for the latest release that is not a prerelease, and there is none.

The shell installer now installs on Amazon Linux 2023, x86_64 and aarch64. It required glibc 2.35 and refused Amazon Linux 2023's 2.34, although the binaries need no newer than 2.34. It now requires 2.34, and a release fails if a Linux binary would need more.

**x86_64 macOS is no longer built.** Releases cover Linux on x86_64 and aarch64 and macOS on Apple silicon. A `kleya` built from source on an Intel Mac cannot `kleya update` and says that no release is published for its target.

`kleya remote copy HANDLE SOURCE DEST` [copies one file](docs/nodes.md#resumable-blake3-file-copy-kleya-node-copy) from or to a box, with the box path written after a colon. Copies are streamed without a size limit, checked by BLAKE3 and written atomically. `--force` replaces an existing destination and `--resume` continues an interrupted copy from the box. A file's stream is compressed like a program's, with the same `KLEYA_NO_COMPRESSION=1`. Between London and Virginia 1 GiB arrives in 3 to 4 seconds, as fast as `remote exec cat`.

`kleya update`, also `kleya upgrade`, [replaces the `kleya` you run with the newest release](docs/getting-started.md#6-update-kleya). It shows the installed and the available version and asks first. `--yes` skips the question, `--check` only reports, `--version` installs a named release and `--pre` considers prereleases. Without a terminal and without `--yes` it refuses. The download is verified against a BLAKE3 digest that releases now publish as `blake3.sum`, and a release without one is refused, which includes every release up to `v0.1.0-rc.4`.

`kleya remote update BOX` pushes the service of your `kleya`'s revision to a paired box, so a box no longer has to be relaunched after the CLI is updated or rebuilt. It works whatever revision the box runs. The box checks the executable's BLAKE3 digest and revision before it swaps it in, keeps the previous one, and puts it back if the new service does not start or is not seen working by the controller within two minutes. Use `--binary FILE` to push a Linux executable you built, which a `kleya` that is not a release needs. Boxes launched before this release cannot take an update and must be relaunched. **The service now runs from `/opt/kleya/bin/kleya`**, owned by `ec2-user`, with `/usr/local/bin/kleya` a link to it.

Output from `remote exec` and `remote harness`, and input piped to them, is no longer held to about 16 MiB/s on a long path. Between London and Virginia 1 GiB of output took 2.6 seconds, down from 66. Without `--pty` these commands now [compress their streams with zstd](docs/nodes.md#interactive-exec-harness-and-connect), which carries text about three times faster on links slower than about 2 Gbit/s and over a relay. Compression is on by default. Set `KLEYA_NO_COMPRESSION=1` on a faster link, where it costs more time than it saves. A command on a kept connection saves one network round trip. Each end may hold up to 64 MiB per stream, and 136 MiB per connection, for a reader that has stopped reading.

The CLI and the Linux service must now be built from the same revision, and each announces the commit it was built from. A command to a box whose service is from another revision ends at once and [names both revisions](docs/troubleshooting.md#revision-mismatch-between-kleya-and-kleya-noded-exit-74). `KLEYA_ALLOW_REVISION_MISMATCH=1` connects anyway, with a warning, so that a box can be given a new service. After updating or rebuilding the CLI, the first command reports the revision of the daemon the earlier build left running and asks for `kleya daemon stop`.

Kleya now starts a [local daemon](docs/architecture.md#core-kleyad) on demand to reuse authenticated iroh connections between commands. Update both ends for reuse. A home directory too long for a Unix socket path falls back to a direct connection with a warning.

**Breaking change.** Launch now defaults to an outbound iroh service with SSH disabled. Set up a [pinned Linux artifact and enrollment](docs/nodes.md) before launching. Automatic enrollment requires a dedicated KMS key and restricted instance profile. Manual enrollment requires independent fingerprint verification. Use `launch --ssh` for templates, SSH grants, forwarding or tmux. Existing service jobs never replay on reconnect.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
