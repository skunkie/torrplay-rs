# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check live and freed samples from a native bounded-profiler run."""

from pathlib import Path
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
