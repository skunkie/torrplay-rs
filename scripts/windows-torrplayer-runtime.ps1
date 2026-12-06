# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

function Resolve-TorrPlayerRuntime {
    param([string] $Directory, [string] $Target)

    $machine = switch ($Target) {
        'x86_64-pc-windows-msvc' { 0x8664 }
        'aarch64-pc-windows-msvc' { 0xAA64 }
        default { throw "TorrPlayer is not available for $Target." }
    }
    $path = (Resolve-Path -LiteralPath $Directory).Path
    foreach ($name in 'torrplayer.exe', 'torrplay-mpv-surface.exe', 'libmpv-2.dll', 'LICENSE.LGPL', 'NATIVE-NOTICES.txt') {
        if (-not (Test-Path -LiteralPath (Join-Path $path $name) -PathType Leaf)) {
            throw "The TorrPlayer runtime is missing $name."
        }
    }
    foreach ($name in 'torrplayer.exe', 'torrplay-mpv-surface.exe', 'libmpv-2.dll') {
        $reader = [IO.BinaryReader]::new([IO.File]::OpenRead((Join-Path $path $name)))
        try {
            if ($reader.ReadUInt16() -ne 0x5A4D) { throw "$name has no DOS header." }
            $reader.BaseStream.Position = 0x3C
            $header = $reader.ReadUInt32()
            $reader.BaseStream.Position = $header
            if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne $machine) {
                throw "$name is not a native $Target PE image."
            }
        } finally {
            $reader.Dispose()
        }
    }
    $path
}
