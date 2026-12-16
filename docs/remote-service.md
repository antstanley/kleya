# Remote service setup

Kleya runs as `ec2-user` on Amazon Linux 2023. Each box initiates an outbound iroh connection to the controller. You need outbound access to the toolchain, the pinned service artifact, iroh discovery and relays. Discovery and relays can see connection metadata. The controller permits one invocation at a time.

## Local connection daemon

The first command that needs a service connection starts a per-user daemon. Subsequent commands can reuse the authenticated connection without waiting for a new dial. The CLI still checks the AWS account, target, trust record and readiness for each work request. A cold start, a sleeping laptop or a disconnected box can still incur a reconnect delay. The daemon checks that a kept connection still answers before reusing it and otherwise waits for the box to dial again. Update the Linux service as well as the CLI for connection reuse.

Run `kleya daemon status` to see the number of idle connections or whether a command is active. Run `kleya daemon stop` to close idle connections. Stop refuses to interrupt active work. Neither command needs AWS credentials. The daemon holds up to 16 idle connections and exits after 15 minutes without a service request. To run with a temporary endpoint, stop the daemon first and set `KLEYA_NO_DAEMON=1` for that invocation.

Unix socket paths are limited to 103 bytes on macOS and 107 on Linux. When `~/.config/kleya/remote/controller.sock` would be longer, each command prints a warning and connects with a temporary endpoint instead. `kleya daemon status` and `kleya daemon stop` then print `disabled` with the reason.

Auto-start passes only `HOME` from the CLI environment. The daemon closes every other file descriptor it inherited before it opens its own. The daemon uses your controller key and owner-only Unix sockets under `~/.config/kleya/remote`. Enrollment, AWS credentials and terminal handling stay in the foreground CLI. Losing the CLI during attached work closes that session. Kleya never retries an interrupted command automatically.

When the controller is offline, the service waits 1–2 seconds, then 2–3 seconds, then 4–5 seconds between attempts. A successful session resets the delay. Each dial can take up to six seconds. The five-second limit applies to the sleep alone. Idle boxes check discovery more often so a returning controller spends less time waiting for the next dial.

The service manages processes directly. Everything you run shares the development user's files, network, sudo and instance-role access. Use only trusted jobs, tools and configuration. Keep secrets out of documents and command lines.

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

A copy goes through the same account check, trust record and readiness check as every other remote command, and works with or without the local daemon. It is binary safe and has no size limit. Each end holds at most about 1.5 MiB of the file at a time.

The receiving end writes a temporary file beside the destination and hashes what it writes. The sending end reports the length and BLAKE3 digest of what it read. Only when both match does the file get its final name, after an fsync and with the source's permission bits. Ownership and timestamps are not copied. A lost connection, Ctrl-C or a failed check removes the temporary file and leaves the destination name as it was. When the box cannot store an upload, for example because its disk is full, it stops the transfer at once and the command ends with the box's reason instead of sending the rest. On success the command prints `copied N bytes blake3=HEX`, which you can compare with `b3sum FILE` on either side. `b3sum` is not part of a base system. Install it with `cargo install b3sum` or from your package manager.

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
| Session ended before the box answered, for example a box or local daemon older than this command | `the session ended before the box accepted the copy` | 74 |

File copy adds requests to the existing protocol. The other commands keep working between an older and a newer end. A box that predates file copy closes the session when asked for one, and the command reports that the session ended instead of waiting. It cannot tell an older box from a dropped connection, so it names both. If the box or the local daemon is older, update the box, run `kleya daemon stop` so the next command starts a current local daemon, and retry.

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

- For manual enrollment use a public HTTPS artifact and `kleya launch --enrollment fingerprint`. No instance profile or KMS key is attached. Obtain the full fingerprint by running `kleya service fingerprint` as root or the development user through an independent trusted console. Use `kleya remote enroll dev --fingerprint HEX` to verify it. This also explicitly switches a pending automatic launch to manual mode. A mismatch leaves it pending in manual mode.
- Keep `~/.config/kleya/remote` and `/var/lib/kleya` private. Never clone the box identity. A lost or compromised controller key requires terminating and replacing affected boxes.
- After a lost launch response, rerun in the same account and region. The journal uses the provider client token to recover an unambiguous launch. Inspect unresolved cases in EC2 before proceeding. The error names the journal file. Remove it only after confirming that no instance from that launch exists. Until then new launches are refused, while boxes that already have a trust record stay reachable with a warning. A recovered launch does not replay work. For an unknown operation outcome, inspect remote state before deciding whether to repeat it.
- `kleya remote revoke dev` needs a live connection and disables access. Offline revocation is unconfirmed. `kleya terminate dev` uses the provider and removes the binding after confirmed termination. Failed bootstrap and cancellation leave the instance running.
- Use `kleya launch --ssh` for legacy templates, key pairs, forwarding or tmux. There is no SSH fallback for a service box.
