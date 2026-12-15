# Unreleased

Output from `remote exec` and `remote harness`, and input piped to them, is no longer held to about 16 MiB/s on a long path. Between London and Virginia 1 GiB of output took 2.6 seconds, down from 66. Without `--pty` these commands now [compress their streams with zstd](docs/remote-service.md#protocol-versions-and-transfer-speed) when both ends are current, which carries text about three times faster on links slower than about 2 Gbit/s and over a relay. Set `KLEYA_NO_COMPRESSION=1` on a faster link. A command on a kept connection saves one network round trip. Each end may hold up to 64 MiB per stream, and 136 MiB per connection, for a reader that has stopped reading.

The CLI and the Linux service now speak protocol 2 and still accept protocol 1, so either end can be updated first and the two work together without the additions until both are current. After updating the CLI run `kleya daemon stop` once if a command reports an incompatible local daemon.

Kleya now starts a [local daemon](docs/remote-service.md#local-connection-daemon) on demand to reuse authenticated iroh connections between commands. Update both ends for reuse. A home directory too long for a Unix socket path falls back to a direct connection with a warning.

**Breaking change.** Launch now defaults to an outbound iroh service with SSH disabled. Set up a [pinned Linux artifact and enrollment](docs/remote-service.md) before launching. Automatic enrollment requires a dedicated KMS key and restricted instance profile. Manual enrollment requires independent fingerprint verification. Use `launch --ssh` for templates, SSH grants, forwarding or tmux. Existing service jobs never replay on reconnect.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
