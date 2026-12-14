# Disposable entry for a Windows user on a CI runner.
param([switch]$ThroughWSL)
$ErrorActionPreference = 'Stop'
$label = 'test-' + [Guid]::NewGuid().ToString('N')
$target = "Kleya/session/agent/$label"
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$path = Join-Path $PSScriptRoot kleya-session.ps1
$code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes([IO.File]::ReadAllText($path)))
function Invoke-Bridge([string]$user,[string]$preset) {
    $json = @{sid=$user; preset=$preset; selector=$label} | ConvertTo-Json -Compress
    if ($ThroughWSL) {
        $result = wsl.exe --cd $PSScriptRoot --exec /bin/sh ./test-wsl.sh $user $preset $label $code
    } else {
        $result = $json | powershell.exe -NonInteractive -NoProfile -EncodedCommand $code
    }
    if ($LASTEXITCODE -ne 0) { return "exit-$LASTEXITCODE" }
    return $result
}
try {
    cmdkey.exe "/generic:$target" /user:fixture /pass:synthetic
    if ($LASTEXITCODE -ne 0) { throw "create failed" }
    $encoded = Invoke-Bridge $sid agent
    if ($encoded -like 'exit-*' -or $encoded -in @('denied','cancel')) { throw "lookup unavailable ($encoded)" }
    if ([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($encoded)) -ne 'synthetic') { throw 'wrong value' }
    if ((Invoke-Bridge $sid github) -ne 'denied') { throw 'wrong preset' }
    if ((Invoke-Bridge 'S-1-0-0' agent) -ne 'exit-2') { throw 'wrong user' }
} finally {
    cmdkey.exe "/delete:$target"
    if ($LASTEXITCODE -ne 0) { throw 'cleanup failed' }
}
if ((Invoke-Bridge $sid agent) -ne 'denied') { throw 'removed entry still available' }
