# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

$ErrorActionPreference = 'Stop'

if (-not $IsWindows) { throw 'Run this script with PowerShell 7 on Windows.' }
$triple = (rustc -vV | Select-String -Pattern '^host: (.+)$').Matches[0].Groups[1].Value
switch ($triple) {
    'x86_64-pc-windows-msvc' {
        $architecture = 'x64'
        $mpvArchitecture = 'x86_64'
        $tools = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
        $checksum = '8e5f77430efc53ef175804ba6618527e3af0448a0dcabf04d3cc72659d1a6fce'
    }
    'aarch64-pc-windows-msvc' {
        $architecture = 'arm64'
        $mpvArchitecture = 'aarch64'
        $tools = 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
        $checksum = 'e5092a8ec0878127fcac2c33d15c566c569bd9dcf13cee4829ae91a2770abbcb'
    }
    default { throw "TorrPlayer does not support Rust target $triple on Windows." }
}
if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ine $architecture) {
    throw "Use a native $architecture Rust toolchain on matching Windows hardware."
}

$version = 'v0.42.0'
$sourceRevision = 'b0841e8c4d156b8403dc1876c4cbd9011eb583f3'
$release = "https://github.com/mpv-player/mpv/releases/tag/$version"
$asset = "libmpv-$version-$mpvArchitecture-w64-mingw32-lgpl.zip"

function Confirm-MpvArchive {
    param([string] $Path)
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -ne $checksum) {
        throw "The libmpv archive has the wrong SHA-256 checksum. Remove $Path and retry."
    }
}

function Save-MpvArchive {
    param([string] $Path)
    Invoke-WebRequest -Uri "https://github.com/mpv-player/mpv/releases/download/$version/$asset" -OutFile $Path
    Confirm-MpvArchive $Path
}

function Copy-MpvRuntime {
    param([string] $Sdk, [string] $Destination)
    Copy-Item -LiteralPath (Join-Path $Sdk 'libmpv-2.dll'), (Join-Path $Sdk 'LICENSE.LGPL') -Destination $Destination
    @"
TorrPlayer for Windows $architecture uses the upstream libmpv $version build under LGPLv3.
See LICENSE.LGPL in this directory. libmpv is dynamically linked. Close
TorrPlayer before replacing libmpv-2.dll with an ABI-compatible $architecture build.

Upstream release: $release
Archive: $asset
Archive SHA-256: $checksum
mpv source: https://github.com/mpv-player/mpv/tree/$sourceRevision
Upstream LGPL build job and recipe:
https://github.com/mpv-player/mpv/blob/$sourceRevision/.github/workflows/build.yml
https://github.com/mpv-player/mpv/blob/$sourceRevision/ci/build-mingw64-full.sh
FFmpeg and other dependency sources are listed in the upstream build recipe
and in its builder image recipes at https://github.com/BtbN/FFmpeg-Builds.
"@ | Set-Content -LiteralPath (Join-Path $Destination 'NATIVE-NOTICES.txt') -Encoding utf8
}

if ($env:VSCMD_ARG_TGT_ARCH -ne $architecture) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    $visualStudio = & $vswhere -latest -products '*' -requires $tools -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $visualStudio) { throw "Visual Studio $architecture build tools are missing." }
    Import-Module (Join-Path $visualStudio 'Common7/Tools/Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $visualStudio -SkipAutomaticLocation -DevCmdArguments "-arch=$architecture -host_arch=$architecture"
}

function Invoke-Checked {
    param([string] $Program, [string[]] $Arguments)
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program exited with status $LASTEXITCODE."
    }
}

. (Join-Path $PSScriptRoot 'windows-torrplayer-runtime.ps1')

$root = Split-Path -Parent $PSScriptRoot
$target = Join-Path $root 'target/gpui-player'
$output = Join-Path $root 'target/torrplayer-windows'
$cache = Join-Path $target $asset
$stage = Join-Path $target ([Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage -Force | Out-Null
Push-Location $root
try {
    if (-not (Test-Path -LiteralPath $cache -PathType Leaf)) {
        $download = Join-Path $stage $asset
        Save-MpvArchive $download
        Move-Item -LiteralPath $download -Destination $cache -Force
    }
    Confirm-MpvArchive $cache
    $sdk = Join-Path $stage 'sdk'
    Expand-Archive -LiteralPath $cache -DestinationPath $sdk

    Invoke-Checked cargo @('build', '--locked', '--release', '--manifest-path',
        'player/Cargo.toml', '--target', $triple, '--target-dir', $target)

    # The upstream archive includes the MinGW import library. Generate the
    # MSVC equivalent for the libmpv entry points used by the renderer.
    $definition = Join-Path $stage 'libmpv.def'
    @'
LIBRARY libmpv-2.dll
EXPORTS
    mpv_client_api_version
    mpv_command_async
    mpv_create
    mpv_error_string
    mpv_initialize
    mpv_observe_property
    mpv_render_context_create
    mpv_render_context_free
    mpv_render_context_render
    mpv_render_context_update
    mpv_set_option_string
    mpv_terminate_destroy
    mpv_wait_event
'@ | Set-Content -LiteralPath $definition -Encoding ascii
    $library = Join-Path $stage 'libmpv.lib'
    Invoke-Checked lib.exe @('/NOLOGO', "/MACHINE:$architecture", "/DEF:$definition", "/OUT:$library")

    $app = Join-Path $stage 'player'
    New-Item -ItemType Directory -Path $app | Out-Null
    $renderer = Join-Path $app 'torrplay-mpv-surface.exe'
    $object = Join-Path $stage 'mpv-surface.obj'
    Invoke-Checked cl.exe @('/nologo', '/std:c11', '/O2', '/W4', '/MT',
        '/D_CRT_SECURE_NO_WARNINGS', "/I$sdk/include", "/Fo$object",
        "/Fe$renderer", 'player/mpv-surface.c', $library)
    Copy-Item -LiteralPath (Join-Path $target "$triple/release/torrplayer.exe") -Destination $app
    Copy-MpvRuntime $sdk $app
    $player = Join-Path $app 'torrplayer.exe'
    [void] (Resolve-TorrPlayerRuntime $app $triple)
    $manifest = Join-Path $root 'player/torrplayer-windows.manifest'
    $embeddedManifest = Join-Path $stage 'embedded-player.manifest'
    Invoke-Checked mt.exe @('-nologo', '-manifest', $manifest, "-outputresource:$player;#1")
    Invoke-Checked mt.exe @('-nologo', "-inputresource:$player;#1", "-out:$embeddedManifest")
    $embedded = [xml](Get-Content -LiteralPath $embeddedManifest -Raw)
    $namespaces = [System.Xml.XmlNamespaceManager]::new($embedded.NameTable)
    $namespaces.AddNamespace('dpi', 'http://schemas.microsoft.com/SMI/2016/WindowsSettings')
    if ($embedded.SelectSingleNode('//dpi:dpiAwareness', $namespaces).InnerText -cne 'PerMonitorV2') {
        throw 'The staged TorrPlayer executable is missing its PerMonitorV2 DPI manifest.'
    }
    $namespaces.AddNamespace('asm', 'urn:schemas-microsoft-com:asm.v1')
    $controls = $embedded.SelectSingleNode(
        '//asm:dependentAssembly/asm:assemblyIdentity[@name="Microsoft.Windows.Common-Controls"]', $namespaces)
    if ($controls.version -ne '6.0.0.0') {
        throw 'The staged TorrPlayer executable is missing the Common Controls v6 dependency.'
    }
    Invoke-Checked $player @('--surface-version')

    if (Test-Path -LiteralPath $output) {
        Remove-Item -LiteralPath $output -Recurse -Force
    }
    Move-Item -LiteralPath $app -Destination $output
    Write-Output $output
} finally {
    Pop-Location
    Remove-Item -LiteralPath $stage -Recurse -Force
}
