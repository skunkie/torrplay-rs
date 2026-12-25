# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Link the Cargo output into the Tauri project and check the packaged ABI."""

import json
from pathlib import Path
import subprocess
import sys
from zipfile import ZipFile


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


def verify_library(abi, apk):
    name = f"lib/{abi}/{LIBRARY}"
    with ZipFile(apk) as archive:
        if archive.namelist().count(name) != 1 or not archive.getinfo(name).file_size:
            raise ValueError(f"Expected one nonempty {name} in {apk}")


if __name__ == "__main__":
    action, abi, argument = sys.argv[1:]
    {"link": link_library, "verify": verify_library}[action](abi, argument)
