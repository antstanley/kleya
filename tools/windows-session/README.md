# Windows session bridge for WSL

Use the Linux CLI in WSL with Windows interoperability enabled. The helper runs through Windows PowerShell in the current Windows session. Native Windows execution of the main CLI remains outside scope.

Copy the matching release's `kleya-session.ps1` and `kleya-session.sig` from this directory to `~/.config/kleya/session/` in WSL, preserving LF endings. Pin your Windows SID there as `windows.sid` (one ASCII line). Get it in the intended Windows session with `[Security.Principal.WindowsIdentity]::GetCurrent().User.Value`. Confirm the identity before pinning it. The CLI checks the detached signature against the key embedded at build time and invokes the verified bytes through the fixed System32 interpreter. The request travels through stdin and the response through stdout.

Provision a generic entry under the exact case-sensitive target `Kleya/session/<preset>/<selector>` with the [dedicated item](../../README.md#dedicated-session-items) as a UTF-8 blob of at most 2560 bytes. Install the grant's separate issuer pin and signature in WSL. A mismatched user, missing interop, missing entry or changed helper stops attachment.

Run `test.ps1` on a disposable Windows runner to test an exact lookup, wrong user, wrong preset and removal. For packaging, run `tar -czf kleya-windows-session.tar.gz kleya-session.ps1 kleya-session.sig README.md` here. Changes to the helper require a new detached Ed25519 signature over the exact script and a corresponding raw public key in `crates/kleya-cli/src/session/bridge.pub`, both base64. The repository contains no signing key.
