# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Verify the bounded export with the standard pprof command."""

from pathlib import Path
import re
import subprocess
import sys

capture, binary, pprof = map(Path, sys.argv[1:])


def report(phase, *filters):
    return subprocess.check_output(
        [
            pprof,
            "-top",
            "-symbolize=local",
            "-sample_index=sampled_live_space",
            "-unit=bytes",
            *filters,
            binary,
            capture / f"{phase}.pb.gz",
        ],
        text=True,
    )


live = report("live", "-focus=known_allocation")
assert "67108864B total" in live and "torrplay_profiler_spike::known_allocation" in live, live
freed = report("freed", "-focus=known_allocation")
assert "of 0 total" in freed, freed
overflow = report("over-limit")
assert re.search(r"Dropped samples since startup: [1-9]\d*", overflow), overflow
assert (capture / "over-limit.pb.gz").stat().st_size <= 384 * 1024
print("pprof resolved the 64 MiB sample, observed its release, and reported dropped samples")
