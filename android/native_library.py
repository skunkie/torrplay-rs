# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Link the Cargo output into the Tauri project and check the packaged ABI."""

import json
from pathlib import Path
import struct
import subprocess
import sys
from zipfile import ZipFile


ELF_MACHINES = {"arm64-v8a": 183, "x86_64": 62}
PAGE_BYTES = 16 * 1024
LIBRARY = "libtorrplay_android.so"


def link_library(abi, triple):
    # Cargo resolves relative target directories and build.target-dir overrides.
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    )
    target = Path(json.loads(metadata)["target_directory"])
    source = (target / triple / "debug" / LIBRARY).resolve(strict=True)
    destination = Path("gen/android/app/src/main/jniLibs") / abi / LIBRARY
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.unlink(missing_ok=True)
    destination.symlink_to(source)


def single_apk(directory):
    outputs = list(Path(directory).glob("*.apk"))
    if len(outputs) != 1 or not outputs[0].is_file():
        raise ValueError(f"Expected exactly one APK in {directory}")
    return outputs[0]


def verify_library(abi, apk):
    name = f"lib/{abi}/{LIBRARY}"
    with ZipFile(apk) as archive:
        if archive.namelist().count(name) != 1:
            raise ValueError(f"Expected one {name} in {apk}")
        for member in archive.infolist():
            if member.filename.endswith(".so"):
                with archive.open(member) as library:
                    verify_elf(library, abi, member.filename, member.file_size)


def verify_elf(library, abi, name, size):
    # Both targets require a little-endian ELF64 shared object (ET_DYN).
    header = library.read(64)
    if (abi not in ELF_MACHINES or len(header) != 64
            or header[:7] != b"\x7fELF\x02\x01\x01"
            or struct.unpack_from("<HHI", header, 16) != (3, ELF_MACHINES[abi], 1)
            or struct.unpack_from("<H", header, 52)[0] != 64):
        raise ValueError(f"Invalid {abi} ELF header in {name}")

    # zipalign checks the APK entry. The loader also maps every PT_LOAD
    # segment at its own file offset and virtual address.
    offset, = struct.unpack_from("<Q", header, 32)
    stride, count = struct.unpack_from("<HH", header, 54)
    if offset < 64 or stride != 56 or not 1 <= count <= 65536 // stride or offset + count * stride > size:
        raise ValueError(f"Invalid program header table in {name}")
    library.seek(offset)
    found = False
    for _ in range(count):
        kind, _, start, address, _, length, memory, alignment = struct.unpack("<II6Q", library.read(stride))
        if kind != 1:
            continue
        found = True
        if length > memory or start + length > size:
            raise ValueError(f"Invalid PT_LOAD extent in {name}")
        if (alignment < PAGE_BYTES or alignment & (alignment - 1)
                or start % alignment != address % alignment):
            raise ValueError(f"PT_LOAD in {name} does not support 16 KB pages")
    if not found:
        raise ValueError(f"Missing PT_LOAD in {name}")


if __name__ == "__main__":
    action, abi, argument = sys.argv[1:]
    if action == "verify":
        apk = single_apk(argument)
        verify_library(abi, apk)
        print(apk)
    elif action == "link":
        link_library(abi, argument)
    else:
        raise ValueError(f"Unknown action: {action}")
