# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check the minimum macOS version of every slice in the given Mach-O files."""

import re
import subprocess
import sys


def version_tuple(version):
    parts = tuple(map(int, version.split(".")))
    return parts + (0,) * (3 - len(parts))


def minimum_version(output):
    modern = re.search(
        r"^\s*cmd LC_BUILD_VERSION\n\s*cmdsize \d+\n"
        r"\s*platform MACOS\n\s*minos (\d+\.\d+(?:\.\d+)?)$",
        output,
        re.MULTILINE,
    )
    legacy = re.search(
        r"^\s*cmd LC_VERSION_MIN_MACOSX\n\s*cmdsize \d+\n"
        r"\s*version (\d+\.\d+(?:\.\d+)?)$",
        output,
        re.MULTILINE,
    )
    versions = [match[1] for match in (modern, legacy) if match]
    if not versions:
        raise ValueError("no macOS deployment target found")
    return max(versions, key=version_tuple)


def check_image(image, limit):
    arches = subprocess.check_output(["xcrun", "lipo", "-archs", image], text=True).split()
    if not arches:
        raise ValueError(f"{image}: no Mach-O slices found")
    for arch in arches:
        output = subprocess.check_output(
            ["xcrun", "vtool", "-arch", arch, "-show-build", image], text=True
        )
        try:
            minimum = minimum_version(output)
        except ValueError as error:
            raise ValueError(f"{image} ({arch}): {error}") from error
        if version_tuple(minimum) > version_tuple(limit):
            raise ValueError(f"{image} ({arch}) requires macOS {minimum}; maximum is {limit}")
        print(f"{image} ({arch}): minimum macOS {minimum}")


if __name__ == "__main__":
    try:
        limit, *images = sys.argv[1:]
        if not images:
            raise ValueError("specify at least one Mach-O image")
        for image in images:
            check_image(image, limit)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
