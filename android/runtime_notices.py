# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Complete the Android notices with the selected Gradle runtime artifacts."""

from io import BytesIO
from pathlib import Path
import re
import sys
from zipfile import ZipFile


ASSET = "assets/THIRD-PARTY-NOTICES.txt"
NOTICE = re.compile(r"(license|notice|copying|copyright)([-._].*)?", re.I)


def notices(archive):
    for name in archive.namelist():
        leaf = name.rsplit("/", 1)[-1]
        if NOTICE.fullmatch(leaf) or leaf.lower().endswith(".license"):
            yield archive.read(name).decode("utf-8-sig").strip()
        elif name == "classes.jar" or (name.startswith("libs/") and name.endswith(".jar")):
            with ZipFile(BytesIO(archive.read(name))) as nested:
                yield from notices(nested)


def render(base, inventory):
    packages = set()
    texts = {}
    for row in inventory.read_text().splitlines():
        package, location = row.split("\t")
        packages.add(package)
        if location:
            with ZipFile(location) as archive:
                for text in notices(archive):
                    if text:
                        texts.setdefault(text, set()).add(package)
    for prefix in ("androidx.", "org.jetbrains.kotlin:kotlin-stdlib:"):
        if not any(package.startswith(prefix) for package in packages):
            raise ValueError(f"Missing Android runtime dependency matching {prefix}")
    lines = [base.read_text().rstrip(), "", "Android runtime dependencies", "", *sorted(packages)]
    for text, owners in sorted(texts.items()):
        lines.extend(["", *sorted(owners), "", text])
    return ("\n".join(lines) + "\n").encode()


def verify(apk, expected):
    with ZipFile(apk) as archive:
        if archive.namelist().count(ASSET) != 1 or archive.read(ASSET) != expected:
            raise ValueError("Packaged notices do not match the resolved Android runtime")


if __name__ == "__main__":
    base, inventory, output = map(Path, sys.argv[1:])
    expected = render(base, inventory)
    if output.suffix == ".apk":
        verify(output, expected)
    else:
        output.write_bytes(expected)
