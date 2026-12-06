# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

<#
.SYNOPSIS
Builds the service edition's MSI, as ADR 13 decides.

.DESCRIPTION
The Tauri bundler makes an MSI for the computer from the client, the desktop
crate built with its client feature, with desktop\tauri.client.conf.json and
desktop\tauri.service.conf.json merged over desktop\tauri.conf.json. The
latter adds packaging\windows\service.wxs, which installs torrplay.exe as the
torrplay service. Run it from the repository root once the web client is built
(pnpm build in client), with the Tauri CLI installed and Python 3.11 or
later available as python on PATH. Generating notices requires cargo-about.
Out is the MSI to write. A copy of its third-party notices is written beside
it with .notices.txt appended to the MSI's name. Stage the Windows service
reference at target\reference\msi\help\index.html or pass its path as HelpFile.
Version, when given, replaces the version the MSI carries, so a test can
build a later package to upgrade to. Stage help with that same version.
Notices, when given, supplies the notice file to bundle instead of
generating it. The bundler downloads
WiX itself and checks it against the hash it carries.
PreviewHelpViewer includes the independent viewer in the required Service
feature and targets it from the all-users shortcut for native testing.
TorrPlayer supplies the staged Windows x64 companion for the optional client
feature. Omit it for packages without that feature.

  scripts\build-service-msi.ps1 target\msi\torrplay-service.msi
#>

param(
    [Parameter(Mandatory)]
    [string] $Out,
    [string] $Version,
    [string] $Notices,
    [string] $HelpFile = 'target/reference/msi/help/index.html',
    [switch] $PreviewHelpViewer,
    [string] $TorrPlayer
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Invoke-Checked([string] $Command, [string[]] $Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command $Arguments exited with $LASTEXITCODE" }
}

if (-not (Test-Path -Path 'client/dist/index.html')) {
    throw 'the web client is not built: run pnpm build in client'
}
$checkHelp = @('scripts/check-reference.py', '--msi-help', $HelpFile)
if ($Version) { $checkHelp += @('--version', $Version) }
Invoke-Checked python $checkHelp
$helpPath = (Resolve-Path -LiteralPath $HelpFile).Path
$russianHelpPath = Join-Path (Split-Path -Parent $helpPath) 'ru/index.html'
$playerPath = $null
if ($TorrPlayer) {
    $target = (rustc -vV | Select-String -Pattern '^host: (.+)$').Matches[0].Groups[1].Value
    if ($target -ne 'x86_64-pc-windows-msvc') { throw 'TorrPlayer requires a Windows x64 service installer.' }
    $playerPath = (Resolve-Path -LiteralPath $TorrPlayer).Path
    foreach ($file in 'torrplayer.exe', 'torrplay-mpv-surface.exe', 'libmpv-2.dll', 'LICENSE.LGPL', 'NATIVE-NOTICES.txt') {
        if (-not (Test-Path -LiteralPath (Join-Path $playerPath $file) -PathType Leaf)) {
            throw "The TorrPlayer runtime is missing $file."
        }
    }
}

$repository = (Get-Location).Path
# The variables this sets, which a script shares with the session that runs
# it, so they are put back as they were.
$variables = @('CARGO_TARGET_DIR', 'TAURI_TORRPLAY_SERVICE_EXE', 'TAURI_TORRPLAY_SETTINGS_TEMPLATE',
    'TAURI_TORRPLAY_SETTINGS_ACTION', 'TAURI_TORRPLAY_LICENSE', 'TAURI_TORRPLAY_LICENSE_RTF',
    'TAURI_TORRPLAY_NOTICES', 'TAURI_TORRPLAY_SERVICE_HELP', 'TAURI_TORRPLAY_SERVICE_HELP_RU',
    'TAURI_TORRPLAY_HELP_ICON', 'TAURI_TORRPLAY_PREVIEW_HELP',
    'TAURI_TORRPLAY_MSI_WITH_PLAYER', 'TAURI_TORRPLAY_MSI_PLAYER')
$saved = @{}
foreach ($variable in $variables) {
    $saved[$variable] = [Environment]::GetEnvironmentVariable($variable)
}
$noticePath = (New-TemporaryFile).FullName
$licenseRtf = "$noticePath.rtf"
try {
    Remove-Item -Path Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Invoke-Checked cargo @('build', '--release', '--locked', '-p', 'torrplay', '-p', 'torrplay-msi')
    if ($Notices) {
        Copy-Item -LiteralPath $Notices -Destination $noticePath
    } else {
        $noticeArguments = @('scripts/build-notices.py', $noticePath)
        if ($playerPath) { $noticeArguments += @('--gpui-target', $target) }
        Invoke-Checked python $noticeArguments
    }
    # The fragment's sources, which candle reads from the environment; the
    # bundler passes it only variables whose names start with TAURI.
    $env:TAURI_TORRPLAY_SERVICE_EXE = Join-Path $repository 'target/release/torrplay.exe'
    $env:TAURI_TORRPLAY_SETTINGS_ACTION = Join-Path $repository 'target/release/torrplay_msi.dll'
    $env:TAURI_TORRPLAY_LICENSE = Join-Path $repository 'LICENSES/MIT.txt'
    $env:TAURI_TORRPLAY_NOTICES = $noticePath
    $env:TAURI_TORRPLAY_SETTINGS_TEMPLATE = Join-Path $repository 'packaging/windows/torrplay.env'
    $env:TAURI_TORRPLAY_SERVICE_HELP = $helpPath
    $env:TAURI_TORRPLAY_SERVICE_HELP_RU = $russianHelpPath
    $env:TAURI_TORRPLAY_HELP_ICON = Join-Path $repository 'desktop/icons/help.ico'
    $env:TAURI_TORRPLAY_PREVIEW_HELP = if ($PreviewHelpViewer) { '1' } else { '0' }
    $env:TAURI_TORRPLAY_MSI_WITH_PLAYER = if ($playerPath) { '1' } else { '0' }
    [Environment]::SetEnvironmentVariable('TAURI_TORRPLAY_MSI_PLAYER', $playerPath)

    # Give WiX the RTF directly so Tauri does not convert it as plain text.
    $license = [IO.File]::ReadAllText($env:TAURI_TORRPLAY_LICENSE)
    $paragraphs = ($license.Trim() -split '\r?\n[ \t]*\r?\n+') | ForEach-Object {
        ($_ -replace '\s+', ' ') -replace '[\\{}]', '\$0'
    }
    $rtf = '{\rtf1\ansi\deff0{\fonttbl{\f0\fswiss Segoe UI;}}\pard\ql\sa120\f0\fs18 ' +
        ($paragraphs -join "\par`r`n") + '}'
    [IO.File]::WriteAllText($licenseRtf, $rtf)
    $env:TAURI_TORRPLAY_LICENSE_RTF = $licenseRtf

    # Beside the application's build, which writes torrplay-desktop too.
    $env:CARGO_TARGET_DIR = Join-Path $repository 'desktop/target/client'
    $bundles = Join-Path $env:CARGO_TARGET_DIR 'release/bundle/msi'
    Remove-Item -Recurse -Force -Path $bundles -ErrorAction SilentlyContinue

    $configs = @('--config', 'tauri.client.conf.json', '--config', 'tauri.service.conf.json')
    $versionConfig = $null
    if ($Version) {
        # A file rather than an argument, which PowerShell would requote.
        $versionConfig = New-TemporaryFile
        Set-Content -Path $versionConfig -Value (@{ version = $Version } | ConvertTo-Json) -Encoding utf8NoBOM
        $configs += @('--config', $versionConfig.FullName)
    }
    Push-Location desktop
    try {
        $features = if ($playerPath) { 'windows-client-player' } else { 'client' }
        Invoke-Checked cargo (@('tauri', 'build', '--bundles', 'msi') + $configs +
            @('--', '--locked', '--no-default-features', '--features', $features))
    } finally {
        Pop-Location
        if ($versionConfig) { Remove-Item -Path $versionConfig }
    }
    $built = @(Get-ChildItem -Path $bundles -Filter '*.msi' -File)
    if ($built.Count -ne 1) { throw "the bundler did not make one MSI in ${bundles}: $built" }

    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Out) | Out-Null
    Copy-Item -Path $built[0].FullName -Destination $Out
    Copy-Item -LiteralPath $noticePath -Destination "$Out.notices.txt"
} finally {
    foreach ($variable in $variables) {
        [Environment]::SetEnvironmentVariable($variable, $saved[$variable])
    }
    Remove-Item -LiteralPath $noticePath
    if (Test-Path -LiteralPath $licenseRtf) { Remove-Item -LiteralPath $licenseRtf }
}

Write-Output $Out
