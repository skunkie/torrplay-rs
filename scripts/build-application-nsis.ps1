# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

<#
.SYNOPSIS
Builds the application's Windows installer, as ADR 13 decides.

.DESCRIPTION
The Tauri bundler makes an NSIS installer for the current user that installs
torrplay-desktop.exe with torrplay.exe beside it, from desktop\tauri.conf.json
with desktop\tauri.bundle.conf.json merged over it, and TorrPlay's license
and the third-party notices beside it, from desktop\tauri.notices.conf.json.
The staged offline help is bundled through desktop\tauri.nsis-help.conf.json.
Stage the reference at target\reference\nsis using the command in
docs/development.md or the nsis-reference CI artifact. Run the build from
the repository root once the web client is built (pnpm build in client),
with the Tauri CLI and cargo-about installed and Python 3.11 or later
available as python on PATH. Out is the installer to write. The bundler
downloads NSIS itself and checks it against the hash it carries. Notices,
when given, supplies the prebuilt third-party notices to bundle.

  scripts\build-application-nsis.ps1 target\nsis\torrplay-setup.exe
#>

param(
    [Parameter(Mandatory)]
    [string] $Out,
    [string] $Notices,
    [string] $TorrPlayer
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Invoke-Checked([string] $Command, [string[]] $Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command $Arguments exited with $LASTEXITCODE" }
}

$target = (rustc -vV | Select-String -Pattern '^host: (.+)$').Matches[0].Groups[1].Value
$playerPath = $null
if ($TorrPlayer) {
    if ($target -ne 'x86_64-pc-windows-msvc') { throw 'TorrPlayer requires an x64 Windows installer.' }
    $playerPath = (Resolve-Path -LiteralPath $TorrPlayer).Path
    foreach ($file in 'torrplayer.exe', 'torrplay-mpv-surface.exe', 'libmpv-2.dll', 'LICENSE.LGPL', 'NATIVE-NOTICES.txt') {
        if (-not (Test-Path -LiteralPath (Join-Path $playerPath $file) -PathType Leaf)) {
            throw "The TorrPlayer runtime is missing $file."
        }
    }
}

if (-not (Test-Path -Path 'client/dist/index.html')) {
    throw 'the web client is not built: run pnpm build in client'
}
Invoke-Checked python @('scripts/check-reference.py', '--nsis-help', 'target/reference/nsis/help/index.html')

# The bundler takes an extra executable named for the target, from beside the
# configuration, and installs it without that suffix.
Invoke-Checked cargo @('build', '--release', '--locked', '-p', 'torrplay')
# TorrPlay's license and the third-party notices, which the installer puts
# beside the application, as desktop\tauri.notices.conf.json names them.
$noticesFile = 'target/notices/THIRD-PARTY-NOTICES.txt'
if ($Notices) {
    $sourceNotices = Get-Item -LiteralPath $Notices
    if ($sourceNotices -isnot [System.IO.FileInfo]) {
        throw 'Notices must name a file'
    }
    $destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($noticesFile)
    if ($sourceNotices.FullName -ne $destination) {
        New-Item -ItemType Directory -Force -Path 'target/notices' | Out-Null
        Copy-Item -LiteralPath $sourceNotices.FullName -Destination $destination
    }
} else {
    $noticeArguments = @('scripts/build-notices.py', $noticesFile)
    if ($playerPath) { $noticeArguments += @('--gpui-target', $target) }
    Invoke-Checked python $noticeArguments
}
New-Item -ItemType Directory -Force -Path 'desktop/binaries' | Out-Null
Copy-Item -Path 'target/release/torrplay.exe' -Destination "desktop/binaries/torrplay-$target.exe"

$bundles = 'desktop/target/release/bundle/nsis'
Remove-Item -Recurse -Force -Path $bundles -ErrorAction SilentlyContinue
$settingsCheckVariable = 'TAURI_TORRPLAY_SETTINGS_CHECK_EXE'
$savedSettingsCheck = [Environment]::GetEnvironmentVariable($settingsCheckVariable)
$playerVariable = 'TAURI_TORRPLAY_PLAYER_FILE_PREFIX'
$savedPlayer = [Environment]::GetEnvironmentVariable($playerVariable)
$includePlayerVariable = 'TAURI_TORRPLAY_WITH_PLAYER'
$savedIncludePlayer = [Environment]::GetEnvironmentVariable($includePlayerVariable)
Push-Location desktop
try {
    $env:TAURI_TORRPLAY_SETTINGS_CHECK_EXE = (Resolve-Path '../target/release/torrplay.exe').Path
    if ($playerPath) {
        $playerFilePrefix = $playerPath.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
        [Environment]::SetEnvironmentVariable($playerVariable, $playerFilePrefix)
    } else {
        [Environment]::SetEnvironmentVariable($playerVariable, $null)
    }
    [Environment]::SetEnvironmentVariable($includePlayerVariable, $(if ($playerPath) { '1' } else { '0' }))
    Invoke-Checked cargo @('tauri', 'build', '--bundles', 'nsis', '--config', 'tauri.bundle.conf.json',
        '--config', 'tauri.notices.conf.json', '--config', 'tauri.nsis-help.conf.json', '--', '--locked')
} finally {
    [Environment]::SetEnvironmentVariable($settingsCheckVariable, $savedSettingsCheck)
    [Environment]::SetEnvironmentVariable($playerVariable, $savedPlayer)
    [Environment]::SetEnvironmentVariable($includePlayerVariable, $savedIncludePlayer)
    Pop-Location
}
$built = @(Get-ChildItem -Path $bundles -Filter '*.exe' -File)
if ($built.Count -ne 1) { throw "the bundler did not make one installer in ${bundles}: $built" }

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Out) | Out-Null
Copy-Item -Path $built[0].FullName -Destination $Out
Write-Output $Out
