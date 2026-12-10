# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check live and freed samples from a native bounded-profiler run."""

import argparse
from pathlib import Path, PureWindowsPath
import re
import subprocess

KNOWN_BYTES = 64 * 1024 * 1024


def samples(root, phase):
    header, *rows = (root / f"{phase}.heap.txt").read_text().splitlines()
    return int(header.removeprefix("dropped_samples=")), [
        tuple(row.split()) for row in rows
    ]


def exported_addresses(root, pprof, mapped_name):
    def raw(phase):
        return subprocess.check_output(
            [pprof, "-raw", "-symbolize=none", root / f"{phase}.pb.gz"], text=True
        )

    def known_frames(report):
        return {
            location
            for row in re.finditer(rf"(?m)^\s+1\s+{KNOWN_BYTES}: ([0-9 ]+)$", report)
            for location in row[1].split()
        }

    report = raw("live")
    frames = known_frames(report)
    assert frames, "pprof is missing the known allocation"
    assert not known_frames(raw("freed")), "pprof retained a freed sample"
    locations = [
        (int(address, 16), mapping)
        for location, address, mapping in re.findall(r"(?m)^(\d+): (0x[0-9a-f]+) M=(\d+)", report)
        if location in frames
    ]
    for mapping, start, end, offset, module, build_id in re.findall(
        r"(?m)^(\d+): (0x[0-9a-f]+)/(0x[0-9a-f]+)/(0x[0-9a-f]+) (.+) ([0-9a-f]{8,}) *$",
        report,
    ):
        if PureWindowsPath(module).name.casefold() == mapped_name.casefold():
            start, end, offset = (int(value, 16) for value in (start, end, offset))
            addresses = {address for address, image in locations if image == mapping and start <= address < end}
            if addresses:
                return start, offset, build_id, sorted(addresses)
    raise AssertionError("pprof has no identified probe mapping for the live sample")


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--pprof")
    parser.add_argument("--platform", choices=("android", "macos", "windows"))
    parser.add_argument("--symbolizer", help="Path to atos on macOS or llvm-symbolizer on Windows")
    parser.add_argument("--mapped-name", help="Executable name recorded in the profile")
    args = parser.parse_args(argv)
    if any((args.binary, args.pprof, args.platform, args.symbolizer, args.mapped_name)):
        if not all((args.binary, args.pprof, args.platform)):
            parser.error("symbolization requires --binary, --pprof, and --platform")
        if args.platform in ("macos", "windows") and not args.symbolizer:
            parser.error(f"{args.platform} requires --symbolizer")
        if args.platform == "android" and args.symbolizer:
            parser.error("Android symbolization uses --pprof")
    return args


def symbolize(args):
    mapped_name = args.mapped_name or args.binary.name
    base, offset, build_id, addresses = exported_addresses(args.capture, args.pprof, mapped_name)
    if args.platform == "windows":
        assert offset == 0
        command = [
            args.symbolizer, "--relative-address", "--inlining", f"--obj={args.binary}",
            *(hex(address - base) for address in addresses),
        ]
    elif args.platform == "macos":
        assert offset == 0 and len(build_id) == 32, build_id
        command = [
            args.symbolizer, "-o", args.binary, "-l", hex(base),
            *(hex(address) for address in addresses),
        ]
    else:
        command = [
            args.pprof, "-top", "-symbolize=local", "-focus=known_allocation",
            args.binary, args.capture / "live.pb.gz",
        ]
    symbols = subprocess.check_output(command, text=True)
    assert "known_allocation" in symbols, symbols
    print(f"Resolved known_allocation using the exported load mapping and build ID {build_id}")


def main(argv=None):
    args = parse_args(argv)
    drops, live = samples(args.capture, "live")
    assert drops == 0 and any(
        int(size) == KNOWN_BYTES and frames for size, *frames in live
    ), live
    _, freed = samples(args.capture, "freed")
    assert all(int(size) != KNOWN_BYTES for size, *_ in freed), freed
    print("64 MiB live sample has a stack and disappears after free")
    if args.binary:
        symbolize(args)


if __name__ == "__main__":
    main()
