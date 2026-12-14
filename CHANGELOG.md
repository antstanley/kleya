# Unreleased

Kleya now starts a [local daemon](docs/remote-service.md#local-connection-daemon) on demand to reuse authenticated iroh connections between commands. Update both ends for reuse. A home directory too long for a Unix socket path falls back to a direct connection with a warning.

**Experimental, pending latency measurement.** Through the daemon, exec, harness and shell commands open their input stream only after the box has started the program. A program that fails to start, such as a missing binary, no longer costs the kept connection. Input reaches the remote program about one network round trip later than before, and so do its first output and exit status, because the service relays output only once it holds the input stream. Set `KLEYA_EAGER_INPUT=1` to compare the previous order and `KLEYA_REMOTE_TIMING=1` to print per-command timings. See [input ordering](docs/remote-service.md#input-ordering-experimental).

**Breaking change.** Launch now defaults to an outbound iroh service with SSH disabled. Set up a [pinned Linux artifact and enrollment](docs/remote-service.md) before launching. Automatic enrollment requires a dedicated KMS key and restricted instance profile. Manual enrollment requires independent fingerprint verification. Use `launch --ssh` for templates, SSH grants, forwarding or tmux. Existing service jobs never replay on reconnect.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
