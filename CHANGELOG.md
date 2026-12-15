# Unreleased

`kleya remote copy HANDLE SOURCE DEST` [copies one file](docs/remote-service.md#copy-files) from or to a box, with the box path written after a colon. Copies are streamed without a size limit, checked by SHA-256 and written atomically. `--force` replaces an existing destination and `--resume` continues an interrupted copy from the box. Update the box and restart the local daemon with `kleya daemon stop` before the first copy. An older box closes the session and the command reports it.

Kleya now starts a [local daemon](docs/remote-service.md#local-connection-daemon) on demand to reuse authenticated iroh connections between commands. Update both ends for reuse. A home directory too long for a Unix socket path falls back to a direct connection with a warning.

**Breaking change.** Launch now defaults to an outbound iroh service with SSH disabled. Set up a [pinned Linux artifact and enrollment](docs/remote-service.md) before launching. Automatic enrollment requires a dedicated KMS key and restricted instance profile. Manual enrollment requires independent fingerprint verification. Use `launch --ssh` for templates, SSH grants, forwarding or tmux. Existing service jobs never replay on reconnect.

**AWS profile migration warning** — Previously ignored Kleya profile settings now apply to EC2 and SSM. A non-default file value can change your target account without a new flag. Check your config and identity before upgrading. Environment credentials can still determine the effective identity. Profile selection does not verify the account.
