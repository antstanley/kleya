#!/bin/sh
# Generate the request inside WSL like the Linux CLI. Keep PowerShell
# progress on its own stream, separate from the base64 response.
set -eu
powershell=/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe
request=$(printf '{"sid":"%s","preset":"%s","selector":"%s"}' "$1" "$2" "$3")
result=$(printf '%s\n' "$request" | "$powershell" -NoLogo -NonInteractive -NoProfile -EncodedCommand "$4" 2>/dev/null)
printf '%s\n' "$result" | tr -d '\r'
