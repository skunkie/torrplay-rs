#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Archive only the tested diagnostic executable, symbols, and notices."""

import hashlib
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile


NOTICES = Path("target/notices/THIRD-PARTY-NOTICES.txt")


def arm64_uuid(path):
    output = subprocess.check_output(["dwarfdump", "--uuid", path], text=True, timeout=20)
    ids = re.findall(r"UUID: ([0-9A-Fa-f-]+) \(([^)]+)\)", output)
    if len(ids) != 1 or ids[0][1] != "arm64":
        raise ValueError(f"expected a single arm64 slice in {path}")
    return ids[0][0].lower()


def macos_symbol_files(binary, build_id=None):
    symbols = binary.with_name(binary.name + ".dSYM")
    # Cargo can retain the hashed build filename in a packed dSYM.
    dwarf = symbols / "Contents/Resources/DWARF"
    files = [path for path in dwarf.iterdir() if path.is_file()]
    plist = symbols / "Contents/Info.plist"
    if len(files) != 1 or not plist.is_file():
        raise ValueError(f"invalid debug symbol bundle {symbols}")
    uuid = arm64_uuid(binary)
    if uuid != arm64_uuid(files[0]):
        raise ValueError("debug symbols do not match the executable")
    if build_id is not None and uuid.replace("-", "") != build_id:
        raise ValueError("executable does not match the captured build ID")
    return plist, files[0]


def archive(binary, output, mode, directory):
    files = [binary, Path(__file__).resolve().parents[2] / "LICENSES/MIT.txt", NOTICES]
    if mode == "auto":
        script = "start.ps1" if binary.suffix == ".exe" else "start.sh"
        launcher = directory / script
        template = Path(__file__).with_name(script).read_text(encoding="utf-8")
        launcher.write_text(template.replace("@BINARY@", binary.name), encoding="utf-8")
        launcher.chmod(0o755)
        files.append(launcher)
    if binary.suffix == ".exe":
        files.append(binary.with_name(binary.stem.replace("-", "_") + ".pdb"))
        path = output.with_suffix(".zip")
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as bundle:
            for file in files:
                bundle.write(file, file.name)
    else:
        symbol_files = []
        if sys.platform == "darwin" and binary.name == "torrplay-desktop":
            # Cargo can symlink the public dSYM directory into deps. Ship the
            # verified files under the public name without the build-tree link.
            symbol_files = macos_symbol_files(binary)
        path = output.with_suffix(".tar.gz")
        with tarfile.open(path, "w:gz") as bundle:
            for file in files:
                bundle.add(file, file.name, recursive=False)
            for file in symbol_files:
                bundle.add(file.resolve(strict=True), file.relative_to(binary.parent), recursive=False)
    with path.open("rb") as stream:
        checksum = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
        digest = checksum.hexdigest()
    path.with_name(path.name + ".sha256").write_text(f"{digest}  {path.name}\n", encoding="ascii")


if __name__ == "__main__":
    binary = Path(sys.argv[1])
    with tempfile.TemporaryDirectory() as directory:
        archive(binary, Path(sys.argv[2]), sys.argv[3], Path(directory))
