#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Archive only the tested diagnostic executable, symbols, and notices."""

import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile


NOTICES = Path("target/notices/THIRD-PARTY-NOTICES.txt")


def merge_symbols(binary, arm, intel):
    # Cargo can retain the hashed build filename inside a packed dSYM.
    slices = []
    for bundle in (arm, intel):
        dwarf = bundle / "Contents/Resources/DWARF"
        files = [path for path in dwarf.iterdir() if path.is_file()]
        if len(files) != 1:
            raise ValueError(f"expected one DWARF file in {dwarf}")
        slices.append(files[0])
    contents = binary.with_name(binary.name + ".dSYM") / "Contents"
    output = contents / "Resources/DWARF" / binary.name
    output.parent.mkdir(parents=True)
    shutil.copyfile(arm / "Contents/Info.plist", contents / "Info.plist")
    subprocess.run(["lipo", "-create", "-output", output, *slices], check=True, timeout=120)


def universal_ids(path):
    output = subprocess.check_output(["dwarfdump", "--uuid", path], text=True, timeout=20)
    ids = {arch: uuid.lower() for uuid, arch in re.findall(r"UUID: ([0-9A-Fa-f-]+) \(([^)]+)\)", output)}
    if set(ids) != {"arm64", "x86_64"}:
        raise ValueError(f"missing universal slices in {path}")
    return ids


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
        if binary.name == "torrplay-desktop-universal":
            symbols = binary.with_name(binary.name + ".dSYM")
            dwarf = symbols / "Contents/Resources/DWARF" / binary.name
            if universal_ids(binary) != universal_ids(dwarf):
                raise ValueError("debug symbols do not match the universal executable")
            files.append(symbols)
        path = output.with_suffix(".tar.gz")
        with tarfile.open(path, "w:gz") as bundle:
            for file in files:
                bundle.add(file, file.name, recursive=file.is_dir())
    with path.open("rb") as stream:
        checksum = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
        digest = checksum.hexdigest()
    path.with_name(path.name + ".sha256").write_text(f"{digest}  {path.name}\n", encoding="ascii")


if __name__ == "__main__":
    binary = Path(sys.argv[1])
    if len(sys.argv) > 4:
        merge_symbols(binary, *map(Path, sys.argv[4:]))
    with tempfile.TemporaryDirectory() as directory:
        archive(binary, Path(sys.argv[2]), sys.argv[3], Path(directory))
