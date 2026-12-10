# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check live and freed samples from a native bounded-profiler run."""

from pathlib import Path
import struct
import subprocess
import sys

root = Path(sys.argv[1])
known_bytes = 64 * 1024 * 1024


def samples(phase):
    header, *rows = (root / f"{phase}.heap.txt").read_text().splitlines()
    return int(header.removeprefix("dropped_samples=")), [
        tuple(row.split()) for row in rows
    ]


drops, live = samples("live")
assert drops == 0 and any(
    int(size) == known_bytes and frames for size, *frames in live
), live
_, freed = samples("freed")
assert all(int(size) != known_bytes for size, *_ in freed), freed
print("64 MiB live sample has a stack and disappears after free")

if len(sys.argv) > 2:
    binary = Path(sys.argv[2])
    symbolizer = sys.argv[3]
    if (root / "module-base.txt").exists():
        with binary.open("rb") as image:
            image.seek(0x3C)
            pe_header, = struct.unpack("<I", image.read(4))
            image.seek(pe_header + 4 + 20 + 56)
            image_size, = struct.unpack("<I", image.read(4))
        base = int((root / "module-base.txt").read_text(), 16)
        mappings = [(base, base + image_size, 0)]
        flags = ["--relative-address", "--inlining", f"--obj={binary}"]
    else:
        mapped_name = sys.argv[4]
        mappings = []
        for region in (root / "modules.maps").read_text().splitlines():
            fields = region.split(maxsplit=5)
            if len(fields) == 6 and Path(fields[5]).name == mapped_name:
                start, end = (int(address, 16) for address in fields[0].split("-"))
                mappings.append((start, end, int(fields[2], 16)))
        flags = ["-C", "-f", "-i", "-e", binary]
    offsets = {
        hex(address - start + offset)
        for size, *frames in live
        if int(size) == known_bytes
        for address in (int(frame, 16) - 1 for frame in frames)
        for start, end, offset in mappings
        if start <= address < end
    }
    assert offsets, "the live sample has no instruction addresses in the probe"
    symbols = subprocess.check_output(
        [symbolizer, *flags, *sorted(offsets)], text=True
    )
    assert "torrplay_profiler_spike::known_allocation" in symbols, symbols
    print("Resolved known_allocation against the matching executable")
