# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-token.ps1')

# Exercise real file creation and cleanup without requiring an installed service.
function icacls.exe {
    if ((Get-Item -LiteralPath $args[0]).Length -ne 0) { throw 'credential written before protection' }
    $script:LASTEXITCODE = $aclExit
}

$root = [IO.Directory]::CreateTempSubdirectory('torrplay-token-')
try {
    $retained = Join-Path $root.FullName 'profiler-token'
    [IO.File]::WriteAllText($retained, 'preserve')
    $aclExit = 0
    $created = Invoke-WithProfilerToken $root.FullName 'test' {
        param($File)
        if ([IO.File]::ReadAllText($File) -cnotmatch '^[0-9a-f]{64}$') { throw 'invalid test credential' }
        $File
    }
    if (Test-Path -LiteralPath $created) { throw 'credential retained after success' }

    try {
        Invoke-WithProfilerToken $root.FullName 'test' {
            param($File)
            if ($File -eq $created) { throw 'credential name reused' }
            throw [InvalidOperationException]::new('injected service failure')
        }
    } catch [InvalidOperationException] {
        if ($_.Exception.Message -ne 'injected service failure') { throw }
    }
    $aclExit = 1
    try {
        Invoke-WithProfilerToken $root.FullName 'test' { throw 'service ran without token protection' }
        throw 'failed ACL setup went unnoticed'
    } catch {
        if ($_.Exception.Message -ne 'could not protect the profiler token file') { throw }
    }
    if (@(Get-ChildItem -LiteralPath $root.FullName -Force).Count -ne 1) { throw 'credential leaked on failure' }

    function New-Guid { 'collision' }
    $collision = Join-Path $root.FullName 'profiler-token-collision'
    [IO.File]::WriteAllText($collision, 'preserve')
    try {
        Invoke-WithProfilerToken $root.FullName 'test' { throw 'unexpected credential reuse' }
        throw 'collision went unnoticed'
    } catch [IO.IOException] {
        # Exclusive creation must fail without claiming ownership of the file.
    }
    foreach ($file in @($retained, $collision)) {
        if ([IO.File]::ReadAllText($file) -ne 'preserve') { throw 'existing credential changed' }
    }
} finally {
    $root.Delete($true)
}
