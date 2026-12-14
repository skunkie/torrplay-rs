# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# PowerShell 7.2 or later. Limit the token to the launching user.
$ErrorActionPreference = 'Stop'
$path = Join-Path ([IO.Path]::GetTempPath()) "torrplay-profiler-$(New-Guid)"
$stream = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
try {
    try {
        $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        & icacls.exe $path /inheritance:r /grant:r "*${sid}:(F)" | Out-Null
        if ($LASTEXITCODE) { throw 'Could not protect the profiler token file' }
        $token = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32)).ToLowerInvariant()
        $stream.Write([Text.Encoding]::ASCII.GetBytes($token))
    } finally {
        $stream.Dispose()
    }
    $start = [Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot '@BINARY@'))
    $start.UseShellExecute = $false
    $start.Environment['TORRPLAY_PROFILER_TOKEN_FILE'] = $path
    foreach ($argument in $args) { $start.ArgumentList.Add($argument) }
    Write-Host "Profiler token file: $path"
    $process = [Diagnostics.Process]::Start($start)
    $process.WaitForExit()
    exit $process.ExitCode
} finally {
    Remove-Item -LiteralPath $path
}
