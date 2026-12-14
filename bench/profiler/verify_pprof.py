# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Verify the bounded export with the standard pprof command."""

from pathlib import Path
import re
import subprocess
import sys


def verify_diversity(pprof, profile):
    raw = subprocess.check_output([pprof, "-raw", "-symbolize=none", profile], text=True, timeout=30)
    addresses = dict(re.findall(r"(?m)^[ \t]*(\d+): (0x[0-9a-f]+) ", raw))
    # Resolve location IDs so duplicate locations cannot inflate diversity.
    rows = re.findall(r"(?m)^[ \t]*1[ \t]+65536: ([0-9 ]+)$", raw)
    # A full bucket can reject a sample while another still has room.
    # Require near-capacity coverage under the four-thread workload.
    assert 3892 <= len(rows) <= 4096, f"unexpected stress occupancy: {len(rows)}"
    stacks = {tuple(addresses[location] for location in row.split()) for row in rows}
    assert len(stacks) >= 32, f"expected diverse live allocation stacks, found {len(stacks)}"
    return len(stacks)


def main():
    capture, binary, pprof = map(Path, sys.argv[1:])

    def report(phase, *filters):
        return subprocess.check_output(
            [pprof, "-top", "-symbolize=local", "-sample_index=sampled_live_space",
             "-unit=bytes", *filters, binary, capture / f"{phase}.pb.gz"],
            text=True, timeout=30,
        )

    live = report("live", "-focus=known_allocation")
    assert "67108864B total" in live and "torrplay_profiler_spike::known_allocation" in live, live
    freed = report("freed", "-focus=known_allocation")
    assert "of 0 total" in freed, freed
    deep = report("deep")
    assert "Dropped samples since startup: 0." in deep, deep
    assert re.search(r"Possibly truncated live stacks at 16 frames: [1-9]\d*", deep), deep
    overflow = report("over-limit")
    assert re.search(r"Dropped samples since startup: [1-9]\d*", overflow), overflow
    assert re.search(r"Possibly truncated live stacks at 16 frames: [1-9]\d*", overflow), overflow
    profile = capture / "over-limit.pb.gz"
    assert profile.stat().st_size <= 3328 * 1024
    count = verify_diversity(pprof, profile)
    print(f"pprof resolved the 64 MiB sample, observed its release and verified {count} stress stacks")


if __name__ == "__main__":
    main()
