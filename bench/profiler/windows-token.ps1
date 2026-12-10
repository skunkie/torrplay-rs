# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Run the service check with a fresh credential in the service data directory.
function Invoke-WithProfilerToken([string] $Directory, [string] $ServiceName, [scriptblock] $Action) {
    $path = Join-Path $Directory "profiler-token-$(New-Guid)"
    # A collision must fail before entering the cleanup scope.
    $stream = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        try {
            & icacls.exe $path /inheritance:r /grant:r "NT SERVICE\${ServiceName}:(R)" '*S-1-5-32-544:(F)' '*S-1-5-18:(F)' | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'could not protect the profiler token file' }
            $token = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32)).ToLowerInvariant()
            $stream.Write([Text.Encoding]::ASCII.GetBytes($token))
        } finally {
            $stream.Dispose()
        }
        & $Action $path
    } finally {
        Remove-Item -LiteralPath $path -ErrorAction Stop
    }
}
