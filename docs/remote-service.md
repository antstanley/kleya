# Remote service setup

Kleya runs as `ec2-user` on Amazon Linux 2023. Each box initiates an outbound iroh connection to the controller. You need outbound access to the toolchain, the pinned service artifact, iroh discovery and relays. Discovery and relays can see connection metadata. The controller permits one invocation at a time.

## Local connection daemon

The first command that needs a service connection starts a per-user daemon. Subsequent commands can reuse the authenticated connection without waiting for a new dial. The CLI still checks the AWS account, target, trust record and readiness for each work request. A cold start, a sleeping laptop or a disconnected box can still incur a reconnect delay. The daemon checks that a kept connection still answers before reusing it and otherwise waits for the box to dial again. A command does not wait for that answer: its readiness check and its first operation travel right behind the daemon's probe, which saves one network round trip on every command over a kept connection. If the kept connection has died, the command waits for the box to dial again and offers the same operation there. The daemon gives a kept connection three seconds to answer and closes one that is slower, for example just after the direct path to the box was lost. That loses nothing: the box takes no step of an operation until the command has read that the box is ready and sent the operation's first stream, which it never does on a connection the daemon gave up. Two cases end with `outcome unknown` instead, and the operation is not offered again: the service restarted between the two connections, or the operation opens a session in a remote terminal, which begins without a stream. Check on the box before repeating such a command. Update the Linux service as well as the CLI for connection reuse.

Run `kleya daemon status` to see the number of idle connections or whether a command is active. Run `kleya daemon stop` to close idle connections. Stop refuses to interrupt active work. A stopping daemon tells each box and waits at most three seconds for a slow path before it exits. Neither command needs AWS credentials. The daemon holds up to 16 idle connections and exits after 15 minutes without a service request. To run with a temporary endpoint, stop the daemon first and set `KLEYA_NO_DAEMON=1` for that invocation.

Unix socket paths are limited to 103 bytes on macOS and 107 on Linux. When `~/.config/kleya/remote/controller.sock` would be longer, each command prints a warning and connects with a temporary endpoint instead. `kleya daemon status` and `kleya daemon stop` then print `disabled` with the reason.

Auto-start passes only `HOME` from the CLI environment. The daemon closes every other file descriptor it inherited before it opens its own. The daemon uses your controller key and owner-only Unix sockets under `~/.config/kleya/remote`. Enrollment, AWS credentials and terminal handling stay in the foreground CLI. Losing the CLI during attached work closes that session. Kleya never retries an interrupted command automatically.

When the controller is offline, the service waits 1–2 seconds, then 2–3 seconds, then 4–5 seconds between attempts. A successful session resets the delay. Each dial can take up to six seconds. The five-second limit applies to the sleep alone. Idle boxes check discovery more often so a returning controller spends less time waiting for the next dial.

## Matching revisions and transfer speed

The CLI and the Linux service on a box must be built from the same revision of Kleya. Nothing is negotiated between them. Each end announces its revision when the service connects: the commit it was built from, with `-dirty` if the sources under `crates/`, `Cargo.toml` or `Cargo.lock` differed from that commit, or the package version for a build made outside a checkout of this repository. If the two differ, the command ends at once with exit status 74 and a message such as:

```text
the service on i-0123456789abcdef0 is built from revision 9a0f0d94c1e2 and this kleya from revision b7abf2c510d2: update the service on the box with kleya remote update i-0123456789abcdef0, or use the kleya of its revision (KLEYA_ALLOW_REVISION_MISMATCH=1 connects anyway)
```

The service writes the matching line to its log, which `journalctl -u kleya` shows on the box. A box that is stopped or unreachable still ends with `service readiness deadline exceeded` after up to 15 minutes.

A box installs its service at launch from the artifact you pinned, and a rebuilt or updated CLI is refused by every box it launched earlier. Move such a box to the CLI's revision with [`kleya remote update`](#update-kleya-and-the-service-on-a-box), which is the one command that works across the difference. `KLEYA_ALLOW_REVISION_MISMATCH=1` is still there for trying a change to the CLI against a running box: the command then works with the service as it is and prints a warning each time. If even the greeting of that service cannot be read, the command is refused all the same and the message says so. The two revisions may not understand each other, so do not use it for other work. Two builds from different uncommitted changes to one commit carry the same revision and are not told apart.

The local daemon is checked the same way. After you update or rebuild the CLI, a daemon started by the earlier build is still running, and the next command reports both revisions and asks you to run `kleya daemon stop`. The command after that starts the new daemon. The override does not apply to the daemon.

Program streams and the start of a command work as follows:

- `remote exec` and `remote harness` without `--pty` compress stdin, stdout and stderr with zstd. Each line is sent as soon as it is written, and binary data is unchanged. PTY sessions, shells, job steps and uploaded documents are not compressed. Text that compresses threefold arrives about three times faster on any link slower than about 2 Gbit/s. Compression is on by default because most links are slower than that. On a faster link the compressor is the slower part: between two hosts with several gigabits between them 1 GiB of CSV took 3.7 seconds compressed and 2.5 seconds uncompressed, and data that does not compress, such as an archive, gains nothing and costs some CPU time at each end. Set `KLEYA_NO_COMPRESSION=1` there to send program streams as they are. The variable is read by the command you run, which asks the box for the same.
- A command on a kept connection needs two network round trips and the box's readiness check before its program's first output arrives, where earlier releases needed three. Between London and Virginia that took 0.30 seconds in place of 0.37.

A single stream is no longer held to about 130 Mbit/s on a long path. Between two hosts in London and Virginia with a 74 ms round trip and several gigabits between them, 1 GiB of random bytes from a remote program took 66 seconds with the earlier release and 2.6 seconds with this one, about 400 MiB/s. The same amount of CSV took 3.7 seconds compressed and 2.5 seconds with `KLEYA_NO_COMPRESSION=1`. With the box's sending rate held to 100 Mbit/s, 100 MB of CSV took 9.2 seconds uncompressed and 3.1 seconds compressed. Piping 1 GiB into a remote program ran at about 230 MiB/s for random bytes and 360 MiB/s for CSV. To carry these rates each end may hold more in memory than before: up to 64 MiB per stream waiting for a reader that has stopped reading, at most 136 MiB for all the streams of one connection however many the other end opens, and up to 128 MiB per connection waiting to be acknowledged. A box that works as intended sends nothing on a connection the daemon keeps idle, so the 16 kept connections cost nothing. Sixteen boxes that all misbehaved could make the daemon hold 16 times 136 MiB. A remote program whose output you stop reading, for example by piping it into a pager, now runs about 64 MiB further before it blocks. A compressed stream that asks its reader for a window larger than 8 MiB is refused.

Kleya uses a direct path between the controller and the box whenever one can be established and falls back to an iroh relay otherwise. The public relays throttle each endpoint, in these measurements to about 1 Mbit/s, and no setting in Kleya changes that. Over a relay 100 MB of random bytes took 14 minutes with either release, and 100 MB of CSV took 846 seconds before and 264 seconds with compression. To time your own path, see the header of `scripts/wire-bench.py`.

The service manages processes directly. Everything you run shares the development user's files, network, sudo and instance-role access. Use only trusted jobs, tools and configuration. Keep secrets out of documents and command lines.

## Update Kleya and the service on a box

`kleya update`, or `kleya upgrade`, replaces the `kleya` you are running with a [published release](https://github.com/antstanley/kleya/releases). It prints the installed and the available version, checks that the executable can be replaced, asks, and only then downloads.

```sh
kleya update --check          # report both versions and change nothing
kleya update                  # ask, then replace this kleya with the newest release
kleya update --yes            # the same without asking, for scripts
kleya update --version 0.1.0  # install that release, even an older one
kleya update --pre            # also consider prereleases
```

- A prerelease such as `0.1.0-rc.5` is offered only to a `kleya` that is itself a prerelease, or with `--pre`. Versions are compared as semantic versions, so `0.1.0` is newer than `0.1.0-rc.5`.
- Without `--yes` the command asks, with no as the default. If standard input is not a terminal it refuses with exit status 2 and changes nothing. Declining ends with exit status 10.
- The download is the release archive for the platform this `kleya` was built for. It is fetched over HTTPS only, and a redirect to anything else is refused. It is accepted only if its BLAKE3 digest is the one the release lists in `blake3.sum`. A release without that file is refused, which includes every release up to `v0.1.0-rc.4`: install those with their installer script. The release pipeline produces no signature or attestation, so there is none to check. The digest comes from the same place as the archive and guards against a damaged or substituted download, not against a release that was itself tampered with.
- The new executable is written beside the old one, run once there (`--version`) and must name the release's version. It is then flushed and renamed over the old one, keeping the old file's mode, so there is never a partly written `kleya` on disk. The archive is unpacked by the system's `tar`, which needs xz support.
- A `kleya` under Homebrew, Nix, snap or a system directory such as `/usr/bin` is left to its package manager. A directory you cannot write to is reported before anything is downloaded.
- `KLEYA_UPDATE_API_URL` names another HTTPS endpoint with GitHub's releases API, for a mirror.

After an update the command stops the local daemon the earlier `kleya` left running. If a command is using it, run `kleya daemon stop` yourself afterwards. Every box you launched earlier still runs the service of the earlier revision and is refused until you update it:

```sh
kleya remote update dev                       # push the release of this kleya's version
kleya remote update dev --binary ./kleya      # push a Linux executable you built
```

`kleya remote update` moves the service on a paired box to the revision of the `kleya` you run, whatever revision the box runs now. It needs no SSH and no other way in: the executable travels over the connection the box makes to you, authenticated by the same pairing as every other command.

1. The command stops the local daemon and waits for the box to connect. A box that already runs your revision is sent nothing. The command still completes a handshake with it, so a service that an interrupted `kleya remote update` left unconfirmed is confirmed and kept.
2. The box names the platform it was built for. Without `--binary`, the command downloads the release of its own version for that platform, verified as above. That only works for a `kleya` that is itself that release: one built from any other commit is told so before it connects, and needs `--binary` with a Linux executable built from the same commit for the box's architecture (`cargo build --locked --release --bin kleya` on AL2023, see below).
3. The box receives the executable beside its own and accepts it only if its BLAKE3 digest is the one announced and if, run on the box, it names your revision. Otherwise the box keeps its service and the command reports why.
4. The box keeps the executable it replaces as `/opt/kleya/bin/kleya.previous`, renames the new one into place and becomes it without a restart of the unit, so programs the service started earlier, such as a Rex session, keep running. No operation is in progress at that moment, because a box serves one connection at a time and this one carries only the update. A program of an earlier command that ignored the signal to end is killed first, which can delay the switch by a few seconds.
5. The command waits up to four minutes for the box to connect again and completes a post-quantum handshake with it (upgrading pre-existing paired trust records to `ML-DSA-65` and `ML-KEM-768` keys on first update), then prints `updated i-… from revision … to …`. That handshake is what the box waits for: a new service that no controller has seen working within two minutes exits, even if it hangs while starting, and systemd puts the previous executable back before the next start. The same happens if the new service fails to start. The command then reports that the box came back on its old revision, or that it has not come back, with exit status 74.

If you interrupt the command after the box took the update, the box restores its previous service two minutes later unless another command of the new revision reaches it first. A box launched before this release cannot take an update: its service does not know the request and its executable sits in a directory only root can write. Launch a new box, or as a last resort replace `/usr/local/bin/kleya` on it with `KLEYA_ALLOW_REVISION_MISMATCH=1 kleya remote exec` and `sudo`, then `sudo systemctl restart kleya`. 

A pushed service that stops for any reason before it is confirmed is replaced by the previous one, also when it exits without an error: the unit counts a stop during the probation as a failure and starts again. If you run `systemctl stop kleya` on the box during a probation, the unit shows as failed and stays stopped, and the previous service is restored when it is next started.

The service's executable and `/opt/kleya/bin` belong to `ec2-user`, because the service replaces its own executable, and `/usr/local/bin/kleya` links to it. So `root` running `kleya` on a box runs a file `ec2-user` can replace. On a Kleya box `ec2-user` has passwordless `sudo` and this gives it nothing it lacks. If you remove that, treat this layout as a path from `ec2-user` to root.

The update exchange is the same in every revision from this one on. It is kept apart from the rest of the protocol for that reason, and carries nothing but an executable that the paired controller, which may already run any program on the box, wants the box to run as its service.

## Prepare a release

Use a matching revision of the controller and the Linux executable. Build on the target architecture on AL2023 with the workspace toolchain and native prerequisites (GCC, G++, make, Perl, CMake and OpenSSL development headers). Publish the **raw executable** at a versioned HTTPS URL or a private S3 object. The current prerelease requires operator-supplied pins. A local macOS binary or a tarball will not work.

```sh
cargo build --locked --release --bin kleya
sha256sum target/release/kleya
aws s3 cp target/release/kleya "s3://$BUCKET/kleya/$(git rev-parse HEAD)/aarch64"
```

On the controller, set the following variables with the URL and trusted digest from your build. For an x86_64 AMI use `KLEYA_SERVICE_X86_64_URL` and `KLEYA_SERVICE_X86_64_SHA256`, select `defaults.ami_alias = "amazon-linux-2023-x86_64"` and choose an x86_64 instance type. The URL and checksum are public launch parameters. Never include credentials or signed query strings.

```sh
export KLEYA_SERVICE_AARCH64_URL="s3://$BUCKET/kleya/$REVISION/aarch64"
export KLEYA_SERVICE_AARCH64_SHA256="$TRUSTED_SHA256"
export KLEYA_AWS_ENROLLMENT_KEY_ARN="$KEY_ARN"
export KLEYA_AWS_ENROLLMENT_PROFILE_ARN="$PROFILE_ARN"
```

## Set up automatic enrollment

Create a dedicated symmetric ENCRYPT_DECRYPT KMS key in the selected account and region. Create a role trusted by `ec2.amazonaws.com` and an instance profile containing just that role. Set the profile ARN above, distinct from the role ARN. In addition to EC2 launch, describe, subnet, security group and AMI parameter permissions, the controller uses STS GetCallerIdentity, IAM GetInstanceProfile and PassRole on the corresponding resources, and KMS DescribeKey and Encrypt on the dedicated key.

Allow the role to read the exact build object with `s3:GetObject` if using S3. The key policy must enable this restricted role permission. Substitute the key ARN in this example and leave the AWS policy variable intact.

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Action": "kms:Decrypt",
    "Resource": "arn:aws:kms:REGION:ACCOUNT:key/KEY-ID",
    "Condition": {
      "Null": {"ec2:SourceInstanceArn": "false"},
      "StringEquals": {
        "kms:EncryptionContext:instance": "${ec2:SourceInstanceArn}",
        "kms:EncryptionContext:purpose": "kleya/enroll/1"
      }
    }
  }]
}
```

Check that no other role policy, key policy or grant provides broader decryption. Preflight checks key and profile metadata only. Test the policy using two instances sharing the role. Encrypt a disposable fixture with the first instance ARN, enrollment purpose, nonce and endpoint IDs. Only the first instance should decrypt it with the original context. Missing or changed context must fail.

Kleya issues a fresh one-use challenge when the CLI is online. The enrollment window is 60 seconds from issuance. Paired boxes reconnect without KMS. At startup the service checks its account, region and instance ID using the EC2 identity document over IMDSv2, including in fingerprint mode. The default launch group has no ingress. Bootstrap masks SSH services and sockets and checks for listeners before installation and on startup. To prevent even brief early-boot SSH daemon runtime, use an image with SSH already disabled.

## Run and update a box

```sh
kleya launch --name dev --dry-run
kleya launch --name dev --machine machine.json --remote-job job.json
kleya remote exec dev -- git --version
kleya remote harness dev -- codex exec -
kleya remote harness dev --pty -- claude
kleya connect dev
```

Without work or an explicit wait, launch returns after Running. The next invocation completes enrollment. Requested work waits up to 15 minutes for authenticated readiness. While waiting or connected, the CLI checks instance state every 15 seconds and disconnects on observed shutdown. A machine update precedes the job, then `--connect` opens a login shell. An admitted program can run longer. Pipes preserve stdout and stderr separately. A PTY combines them and forwards resize and keystrokes. Disconnecting stops attached programs. A shell or PTY harness ends when its foreground program exits, even if a background job still holds the terminal. Expect a few seconds of connection setup per command while the box finds the returning controller. Exec, harness and shells return the child status. Failed jobs return 74 with the step number and available status.

A sample `machine.json` follows. Apply a full replacement with `kleya remote configure dev machine.json`. An omitted terminal selects direct execution. Paths stay under the development home. Choose an existing cwd. Managed files must be under `.config/` outside Kleya state. Preserve local edits before reconfiguration. Unchanged omitted files are removed. A change that cannot be completed is rolled back to the active revision and reported. It never blocks later commands.

```json
{"version":1,"cwd":".","env":{"EDITOR":"vim"},"files":{".config/example/settings":"ready\n"}}
```

For `kleya remote apply dev job.json`, place `prepare.sh` next to the local document. Both inputs are snapshotted before execution. The script runs with Bash -e. Each subsequent command receives a fresh environment with the same overrides, closed stdin and inherited working directory. Failure stops the job. Use literal argv with at most 256 entries including the program. Standalone commands must fit a 64 KiB JSON control frame, including metadata and escaping. The document limit is 64 KiB for jobs and 1 MiB each for machine settings, terminal settings and scripts.

```json
{"version":1,"env":{"RUST_BACKTRACE":"1"},"script":"prepare.sh","commands":[["git","--version"],["rustc","--version"]]}
```

## Copy files

```sh
kleya remote copy dev :build/out.tar.zst ./out.tar.zst
kleya remote copy dev :~/logs/run.csv ./logs/
kleya remote copy dev ./patch.diff :
kleya remote copy dev :data/big.bin . --resume
```

`kleya remote copy HANDLE SOURCE DEST` copies one regular file. Write the path on the box with a leading colon. Exactly one of the two paths has one. A relative path on the box starts in the directory a `remote exec` command starts in, which is the machine `cwd` or the development home. `:~/` means the development home and a lone `:` means that starting directory. Your shell leaves `~` alone after a colon. The box reads and writes as the development user, so a copy reaches only what a command run there could reach. Symlinks are followed. Directories, pipes and devices are refused.

A copy goes through the same account check, trust record and readiness check as every other remote command, and works with or without the local daemon. It is binary safe and has no size limit. The file's stream is compressed with zstd like a program's pipes, and `KLEYA_NO_COMPRESSION=1` turns that off for a file that does not compress on a link faster than about 2 Gbit/s. The digest is always of the file's own bytes. Each end holds about 1.5 MiB of the file itself, and the transport may hold up to 64 MiB more for a receiver that has stopped reading. A copy moves at the rate of `remote exec cat`: between London and Virginia 1 GiB took 2.9 to 4.5 seconds from the box through the local daemon, random bytes or CSV, compressed or not.

The receiving end writes a temporary file beside the destination and hashes what it writes. The sending end reports the length and BLAKE3 digest of what it read. Only when both match does the file get its final name, after an fsync and with the source's permission bits. Ownership and timestamps are not copied. A lost connection, Ctrl-C or a failed check removes the temporary file and leaves the destination name as it was. When the box cannot store an upload, for example because its disk is full, it stops the transfer at once and the command ends with the box's reason instead of sending the rest. Measured to a full filesystem, a 1 GiB upload ended in under a second with about 0.5 MiB sent. On success the command prints `copied N bytes blake3=HEX`, which you can compare with `b3sum FILE` on either side. `b3sum` is not part of a base system. Install it with `cargo install b3sum` or from your package manager.

An existing destination file is never replaced unless you pass `--force`. A destination that is a directory receives the file under its source name. Without `--force` a copy fails with status 2 before anything is transferred, and again at the last step if the file appeared in the meantime. With `--force` a destination that is a symbolic link to a file is replaced itself. The file it pointed to is left alone.

`--resume` applies to copies from the box. The bytes are kept in `DEST.kleya-part` when the copy is interrupted, and the next run with `--resume` continues from them. It hashes the kept bytes once the box is connected and ready, which takes a few seconds per 10 GB. Ctrl-C during that leaves the partial file as it was. The box first checks that its own file still begins with those bytes and starts over if it does not. The final check always covers the whole file. The partial file is locked while a copy uses it, so a second copy to the same destination is refused instead of appending to the same bytes. Copies to the box do not resume. Directories are not copied. Pack them with `tar` over `remote exec` first.

| Failure | Message contains | Status |
|---|---|---|
| Source missing on either side | `source file not found` | 74 |
| Source is a directory, pipe or device | `source is not a regular file` | 74 |
| Source unreadable | `permission denied reading the source file` | 74 |
| Destination directory missing or read-only | `destination directory not found`, `destination directory is not writable` | 74 |
| Destination exists | `destination exists, pass --force to replace it` | 2 |
| Another copy is using `DEST.kleya-part` | `another copy holds this partial download` | 74 |
| Connection lost during the copy | `remote channel interrupted` or `lost service heartbeat` | 74 |
| Session ended before the box answered | `the session ended before the box accepted the copy` | 74 |

A box or local daemon built from another revision is [refused by name](#matching-revisions-and-transfer-speed) before any copy starts. If you connect anyway with `KLEYA_ALLOW_REVISION_MISMATCH=1` to a box that predates file copy, it closes the session when asked for one, and the command reports that the session ended instead of waiting. It cannot tell that from a dropped connection, so the message names both.

When a kept connection has gone silent, the command gives it up and sends the same copy to the connection the box makes next. A copy from the box is simply served again, also when the service on the box restarted in between. A copy to the box had sent no bytes yet.

## Optional external terminals

Install and authenticate harnesses separately. For a persistent remote session, install [Rex for Linux](https://www.superlogical.com/rex/docs/linux/installation) on the box and add this field to your machine document. Reconfigure, then run `kleya remote terminal dev -- claude`. The returned session ID belongs to Rex. Use `kleya remote exec dev -- rex kill SESSION_ID` to close it.

```json
{"terminal":{"name":"rex","launch":["rex","new","--json","--shell=none","--"],"result":"rex-json"}}
```

For cmux, herdr or another desktop terminal, supply your own compatible wrapper on the controller. For example, save this standalone adapter as `desktop.json`.

```json
{"name":"desktop","launch":["/usr/local/bin/kleya-terminal-wrapper","--"],"result":"line"}
```

Run `kleya remote terminal dev --local-adapter desktop.json -- claude`. The wrapper receives a local Kleya PTY command pinned to the selected instance. It must start that command in a terminal and return one session reference on stdout within 30 seconds. The child verifies the account and acquires the controller lock. Session creation acknowledges only the terminal launch.

## Recovery and teardown

- For manual enrollment use a public HTTPS artifact and `kleya launch --enrollment fingerprint`. No instance profile or KMS key is attached. Obtain the full 64-character lowercase hex composite BLAKE3 fingerprint (derived over the box's `Ed25519` and `ML-DSA-65` public keys) by running `kleya service fingerprint` as root or the development user through an independent trusted console. Use `kleya remote enroll dev --fingerprint HEX` to verify it during the post-quantum enrollment handshake. This also explicitly switches a pending automatic launch to manual mode. A mismatch leaves it pending in manual mode.
- Keep `~/.config/kleya/remote` and `/var/lib/kleya` (`identity`, `pqc_identity` and `binding.json`) private. Never clone the box identity. A lost or compromised controller key requires terminating and replacing affected boxes.
- After a lost launch response, rerun in the same account and region. The journal uses the provider client token to recover an unambiguous launch. Inspect unresolved cases in EC2 before proceeding. The error names the journal file. Remove it only after confirming that no instance from that launch exists. Until then new launches are refused, while boxes that already have a trust record stay reachable with a warning. A recovered launch does not replay work. For an unknown operation outcome, inspect remote state before deciding whether to repeat it.
- `kleya remote revoke dev` needs a live connection and disables access. Offline revocation is unconfirmed. `kleya terminate dev` uses the provider and removes the binding after confirmed termination. Failed bootstrap and cancellation leave the instance running.
- Use `kleya launch --ssh` for legacy templates, key pairs, forwarding or tmux. There is no SSH fallback for a service box.
