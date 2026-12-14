#!/bin/sh
# Match the CLI's private pipes. WSL can merge inherited Windows console
# streams, including PowerShell's CLIXML progress output.
set -eu
powershell=/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe
result=$(cat | "$powershell" -NoLogo -NonInteractive -NoProfile -EncodedCommand "$1" 2>/dev/null)
printf '%s\n' "$result" | tr -d '\r'
